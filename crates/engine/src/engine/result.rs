use crate::engine::Engine;
use crate::engine::discovery::{Discovery, InProvider};
use crate::engine::driver::targetdef::{Input, TargetDef};
use crate::engine::driver::{ApplyTransitiveRequest, ParseRequest, outputartifact};
use crate::engine::error::{
    CancelledError, Culprit, CycleError, FileEvalFailed, HashUnknownError, InputDefFailed,
    MissingDep, MultiError, RevisionChangedError, ShellNeedsSingleTarget, TargetFailure,
    TargetNotFoundError, UpstreamFailed,
};
use crate::engine::provider::{
    GetError, GetRequest, GetResponse, ListRequest, ProbeRequest, ProviderExecutor, State,
    TargetSpec,
};
use crate::engine::query::{Candidate, FamilyListing, reconcile_by_name};
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::spec::EngineTargetSpec;
use async_recursion::async_recursion;
use enclose::enclose;
use hcore::hasync::Cancellable;
use hcore::hmemoizer::{downcast_chain_ref, unwrap_arc_err};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::MatchResult;
use hmodel::htpkg::PkgBuf;
use hplugin::diagnostic::{Boundary, StageContext, StageFrame};

use crate::engine::driver::sandbox::Sandbox;
use crate::engine::expand::MergedTransitives;
use crate::engine::link::LinkedTargetDef;
use crate::engine::local_cache::{BlobResidency, CacheArtifact, Manifest, ManifestArtifactType};
use crate::engine::remote_cache::RemoteRevision;
use crate::engine::result_lock::ResultReadGuard;
use anyhow::Context;
use futures::{StreamExt, TryStreamExt};
use hcore::hartifactcontent::{Content, ReadSeek, WalkEntry, WalkEntryKind};
use hmodel::htmatcher::Matcher;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use tokio::task::JoinSet;

/// How long to block on the per-addr result lock before surfacing a "waiting on
/// lock" notice (with the holder's pid) to the progress stream. The notice is
/// purely informational; the wait itself continues until acquired or cancelled.
#[cfg(not(test))]
pub(crate) const RESULT_LOCK_NOTICE: std::time::Duration = std::time::Duration::from_secs(5);

/// Shortened under `cfg(test)`, as `SCRATCH_LOCK_NOTICE` is, so the announced
/// path is testable without a five-second sleep per row.
#[cfg(test)]
pub(crate) const RESULT_LOCK_NOTICE: std::time::Duration = std::time::Duration::from_millis(50);

/// The first and the longest pause of a contended miss's retry
/// ([`contend_for_write`]), before jitter.
const CONTEND_BACKOFF_MIN: std::time::Duration = std::time::Duration::from_millis(5);
const CONTEND_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(100);

/// How a contended miss ([`contend_for_write`]) ended.
enum Contended<W, H> {
    /// This caller holds the write lock: it builds.
    Won(W),
    /// Someone else built it meanwhile: share their hit.
    Hit(H),
}

/// A miss whose write lock was taken: wait for the target's gateway (free
/// once any build of it ends) — never for the readers a blocking `write`
/// queues behind — then re-probe under a read and share a hit; still a miss,
/// take the write lock if it is free now (the winner failed, or the holder was
/// a passing prober), else back off, with jitter, and go round again.
///
/// Every wait is cancellable: the gateway and the read through their own
/// token, the backoff here. Generic over the three steps so each arm can be
/// driven in a test.
async fn contend_for_write<W, G, H, GF, PF>(
    mut try_write: impl FnMut() -> anyhow::Result<Option<W>>,
    mut gateway: impl FnMut() -> GF,
    mut probe: impl FnMut() -> PF,
    ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
) -> anyhow::Result<Contended<W, H>>
where
    GF: Future<Output = anyhow::Result<G>>,
    PF: Future<Output = anyhow::Result<Option<H>>>,
{
    let mut backoff = CONTEND_BACKOFF_MIN;
    loop {
        drop(gateway().await?);
        if let Some(hit) = probe().await? {
            return Ok(Contended::Hit(hit));
        }
        if let Some(write) = try_write()? {
            return Ok(Contended::Won(write));
        }
        tokio::select! {
            () = ctoken.cancelled() => {
                return Err(anyhow::Error::new(hplugin::error::CancelledError));
            }
            () = tokio::time::sleep(jittered(backoff)) => {}
        }
        backoff = (backoff * 2).min(CONTEND_BACKOFF_MAX);
    }
}

/// `d` scaled by a random factor in [0.5, 1.5), so waiters that lost the same
/// race do not retry in lockstep.
fn jittered(d: std::time::Duration) -> std::time::Duration {
    let per_mille = (uuid::Uuid::new_v4().as_u128() % 1000) as u32;
    d * (500 + per_mille) / 1000
}

/// The boxed future produced by `#[async_recursion]` for `result_addr_impl`.
type BoxedResultFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<Arc<EResult>>> + Send + 'a>>;

/// rs carries the parent addr (set by result_addr via with_parent) so the executor
/// does not need to store it separately.
pub(crate) struct EngineProviderExecutor {
    engine: Weak<Engine>,
    /// The request state every callback runs under — or, for an executor built
    /// by [`Self::for_get`], the base it is derived from. Read through
    /// [`Self::rs`], never directly.
    rs: Arc<RequestState>,
    /// Set by [`Self::for_get`]: the provider whose `get` this executor serves,
    /// which every callback must skip (see [`RequestState::with_skip_provider`]).
    skip: Option<Arc<crate::engine::engine::Provider>>,
    /// `rs` with `skip` added to its skip set, built on the first callback.
    /// Most `get`s — every built-in answering `NotFound` — never call back, so
    /// building it up front cost each of them a set clone and two `Arc`s for
    /// nothing.
    skipping_rs: std::sync::OnceLock<Arc<RequestState>>,
    /// True for an executor constructed via [`Self::for_list`] — i.e. one handed
    /// to `Provider::list` by a discovery walk's per-package fan-out. Only
    /// `query()` checks it; `result`/`note_dep`/`states_under`/`states_at` work
    /// regardless.
    ///
    /// Carried on the instance rather than in a tokio task-local deliberately:
    /// a task-local is scoped to one poll chain, so a provider that moves the
    /// executor into a `tokio::spawn`ed task (or calls back across the plugin
    /// ABI seam, where the guest cannot see host task-locals at all) would
    /// silently escape the guard. The instance flag survives any spawn.
    for_provider_list: bool,
}

impl EngineProviderExecutor {
    /// An executor whose callbacks run under `rs` as it is. Every engine
    /// caller hands out [`Self::for_get`] or [`Self::for_list`]; this one is
    /// for tests driving the callbacks directly.
    #[cfg(test)]
    pub(crate) fn new(engine: Weak<Engine>, rs: Arc<RequestState>) -> Self {
        Self {
            engine,
            rs,
            skip: None,
            skipping_rs: std::sync::OnceLock::new(),
            for_provider_list: false,
        }
    }

    /// The executor to hand to `provider`'s `Provider::get`: its callbacks run
    /// under `rs` with `provider` skipped, so a `query` it makes cannot
    /// re-enter its own `list` (and nested resolutions inherit the skip).
    pub(crate) fn for_get(
        engine: Weak<Engine>,
        rs: Arc<RequestState>,
        provider: Arc<crate::engine::engine::Provider>,
    ) -> Self {
        Self {
            engine,
            rs,
            skip: Some(provider),
            skipping_rs: std::sync::OnceLock::new(),
            for_provider_list: false,
        }
    }

    /// The request state callbacks run under.
    fn rs(&self) -> &Arc<RequestState> {
        match &self.skip {
            None => &self.rs,
            Some(provider) => self
                .skipping_rs
                .get_or_init(|| self.rs.with_skip_provider(&provider.name)),
        }
    }

    /// The executor to hand to a `Provider::list` call dispatched by a discovery
    /// walk's per-package fan-out — both `Engine::query`'s (in `query.rs`) and
    /// `EngineProviderExecutor::query`'s own nested one (below) use this for
    /// their `.list(...)` call.
    ///
    /// `ListRequest::executor` hands `list()` implementations the same `query()`
    /// capability `get()` gets (see the ABI note at the `query()` call site). A
    /// provider that calls `executor.query()` back from inside its own `list()`
    /// would nest another K-wide walk under an already-running one — degrading to
    /// pinned memory and scheduler pressure rather than a hard deadlock (nesting
    /// doesn't manufacture extra `PKG_EVAL_SLOTS` permits, see the long comment at
    /// the fan-out), but with no in-tree caller and no diagnostic if a third-party
    /// or out-of-process plugin ever does it by accident. `query()` checks
    /// `for_provider_list` first and fails loudly instead of silently nesting.
    pub(crate) fn for_list(engine: Weak<Engine>, rs: Arc<RequestState>) -> Self {
        Self {
            engine,
            rs,
            skip: None,
            skipping_rs: std::sync::OnceLock::new(),
            for_provider_list: true,
        }
    }
}

impl ProviderExecutor for EngineProviderExecutor {
    fn result<'a>(
        &'a self,
        addr: &'a Addr,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async move {
            let engine = self
                .engine
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("engine dropped"))?;
            // The one way from a spec or a def to a target's run: recorded
            // before the build starts, so neither this target nor anything it
            // needs waits on a cache credential's closure walk, which may be
            // waiting on this very call (D36).
            if engine.has_credentialed_cache() {
                self.rs().needs_built(addr);
            }
            Arc::clone(&engine)
                .result_addr(
                    self.rs().clone(),
                    addr,
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
        })
    }

    fn note_dep<'a>(
        &'a self,
        addr: &'a Addr,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<()>> {
        // Edge-only: register parent → addr (the synchronous cycle check) without
        // executing. parent is already set on `rs` by the enclosing result_addr.
        Box::pin(async move { self.rs().track_dep(addr).map_err(anyhow::Error::new) })
    }

    fn states_under<'a>(
        &'a self,
        prefix: &'a PkgBuf,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move {
            let engine = self
                .engine
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("engine dropped"))?;
            let rs = self.rs().clone();

            // Memoize the whole subtree gather per prefix: a `list` that calls
            // `states_under` for many packages (e.g. the go go_src query) then pays
            // the package walk + probes once, not once per package — which would
            // otherwise flood the blocking pool with concurrent `list_packages`
            // walks. Registers no DepDag edge — states are config, not a dep.
            let states = rs
                .data
                .mem_states_under
                .once(
                    prefix.clone(),
                    enclose!((engine, rs, prefix.clone() => prefix) move || async move {
                        // Enumerate every package at or under `prefix`, then union
                        // each package's own `provider_state`s (all providers).
                        let matcher = Matcher::PackagePrefix(prefix);
                        let pkgs = engine.packages(&matcher, &rs).await?;

                        // One probe per `(package, provider)` pair, overlapped.
                        //
                        // `buffered`, never `buffer_unordered`: `acc` order is
                        // the order plugin-go's `variant::build_universe` walks
                        // the module universe in, which is the order its `list`
                        // emits library addrs in, which reaches a def hash
                        // through `pluginquery` → `plugingroup`. `buffered`
                        // yields in submission order, so `acc` is byte-identical
                        // to what the serial nested loop produced no matter
                        // which probe lands first; `buffer_unordered` would put
                        // completion order — i.e. probe latency — into a build
                        // definition.
                        //
                        // The pair sequence is produced lazily and mapped to
                        // futures one at a time, so the live set stays O(K) —
                        // materializing `packages × providers` up front would be
                        // ~80k `(PkgBuf, Arc)` pairs on a 20k-package workspace,
                        // for no gain. Everything the iterator touches is owned
                        // (the memoized closure's future must be `'static`), so
                        // the registry is shared by `Arc` rather than borrowed.
                        let providers: Arc<Vec<Arc<crate::engine::engine::Provider>>> =
                            Arc::new(engine.providers.clone());
                        let n_providers = providers.len();
                        // Set when the walk is abandoning. A probe is *not* cheap
                        // — `pluginbuildfile::probe` is `run_pkg`, the heaviest
                        // synchronous unit in a build, and it takes a
                        // `PKG_EVAL_SLOTS` permit — so without this the drain
                        // below keeps topping the buffer from the underlying
                        // iterator and Starlark-evaluates the whole workspace
                        // *after* the walk has already failed.
                        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let probes = futures::stream::iter(pkgs.into_iter().flat_map(move |pkg_str| {
                            let pkg = PkgBuf::from(pkg_str.as_str());
                            let providers = Arc::clone(&providers);
                            // `i < n_providers` holds by construction; `get`
                            // rather than `[]` keeps this panic-free without an
                            // unwrap, and without allocating a `Vec` per package.
                            (0..n_providers).filter_map(move |i| {
                                providers
                                    .get(i)
                                    .map(|provider| (pkg.clone(), Arc::clone(provider)))
                            })
                        }))
                        .map(|(pkg, provider)| {
                            enclose!((rs, stop) async move {
                                if rs.ctoken().is_cancelled()
                                    || stop.load(std::sync::atomic::Ordering::Relaxed)
                                {
                                    return Err(anyhow::Error::new(CancelledError));
                                }
                                Engine::probe_one(&rs, &provider, &pkg).await
                            })
                        })
                        .buffered(crate::engine::fanout::discovery_concurrency());
                        tokio::pin!(probes);

                        let mut acc: Vec<State> = Vec::new();
                        loop {
                            match probes.next().await {
                                None => break,
                                Some(Ok(inner)) => acc.extend(inner.iter().cloned()),
                                // Same reason as the two `query` walks: returning
                                // here would drop up to K in-flight probes, each
                                // holding an `Arc<RequestState>`, while this
                                // fan-out is itself running *inside* the
                                // `mem_states_under` cell. Since #241 that is no
                                // longer a leak — dropping a probe releases its
                                // memoizer interest, and the last one out evicts
                                // the `mem_probe_inner` cell and drops its future
                                // — so what the drain buys now is ordering, not
                                // liveness: the request's in-flight probes are
                                // finished before the error escapes, rather than
                                // torn down underneath a caller that may still
                                // want them. `Buffered` refills from the
                                // underlying iterator on every poll, so the drain
                                // visits all N pairs, not just the K in flight;
                                // `stop` is what keeps the tail from costing a
                                // package evaluation each.
                                Some(Err(e)) => {
                                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                    while probes.next().await.is_some() {}
                                    return Err(e);
                                }
                            }
                        }
                        Ok(Arc::new(acc))
                    }),
                )
                .await
                .map_err(unwrap_arc_err)?;
            Ok(states.as_ref().clone())
        })
    }

    fn states_at<'a>(
        &'a self,
        pkg: &'a PkgBuf,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move {
            let engine = self
                .engine
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("engine dropped"))?;
            // `states_under` probes only what the package walk listed. This
            // probes the package it is given, as a `get` in it would, so what
            // must not reach a provider is refused here: a path that is not a
            // package's (`..`, a leading `/`), which a provider would join onto
            // the root, and one `fs.skip` excludes.
            if !engine.may_probe_package(pkg)? {
                return Ok(Vec::new());
            }
            let rs = self.rs();
            // As `probe_segments`: a probe may evaluate the package, which
            // reads the function registry and the codegen index.
            engine.seal_functions();
            engine.open_codegen_index(rs).await?;
            // Each probe is memoized per request, so this needs no cell of its
            // own. Registers no DepDag edge: states are config, not a dep.
            let mut acc = Vec::new();
            for provider in &engine.providers {
                let states = Engine::probe_one(rs, provider, pkg).await?;
                acc.extend(states.iter().filter(|s| s.package == *pkg).cloned());
            }
            Ok(acc)
        })
    }

    fn query<'a>(
        &'a self,
        m: &'a Matcher,
        extra_skip: &'a [String],
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async move {
            // See `EngineProviderExecutor::for_list`: a provider calling back into
            // `query()` from its own `list()` would nest a K-wide walk under an
            // already-running one. Fail loudly here rather than let it silently
            // nest.
            if self.for_provider_list {
                anyhow::bail!(
                    "ListRequest::executor.query() was called from inside Provider::list() \
                     — this would nest a K-wide package walk under an already-running one; \
                     use ProviderExecutor::states_under instead"
                );
            }
            let engine = self
                .engine
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("engine dropped"))?;
            let rs = self.rs().clone();

            let pkgs = engine.packages(m, &rs).await?;

            // One `list` callback surface for the whole walk, not one per
            // (package, provider) pair — it is stateless apart from the engine
            // handle and the request. `for_list`, so a reentrant `query()` on it
            // is caught — see its doc comment.
            let executor: Arc<dyn ProviderExecutor> = Arc::new(EngineProviderExecutor::for_list(
                Arc::downgrade(&engine),
                rs.clone(),
            ));

            // Set when the walk is abandoning; see `Engine::query`.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Owned copy: each package runs as its own `'static` task (see the
            // spawn note below), so the borrowed `extra_skip` cannot cross into
            // it. One `Arc` for the whole walk, cloned per package, not per
            // (package, provider) pair.
            let extra_skip: Arc<[String]> = extra_skip.into();

            // Enumeration overlapped, matcher evaluation serial — the same split,
            // for the same reasons, as `Engine::query`; see the long note there.
            // The short version: the `MatchShrug` arm runs on a *speculative*
            // `RequestState` whose cycle detection is a per-chain breadcrumb walk
            // that bypasses the shared `DepDag`, so two concurrent chains are
            // mutually invisible — which decides by race both which provider wins
            // a shared `mem_spec` cell (and so `hashin`, which folds
            // `def.driver`) and whether a two-chain cycle is reported or hangs.
            // Serial *within this walk* is structural: the arm is in the consumer
            // below, so the fan-out is not polled while it awaits. Across walks it
            // is not guaranteed — see the note in `Engine::query`.
            //
            // ABI note: `ListRequest::executor` hands this `query()` to K
            // concurrent `list` calls, so a provider that calls back into it from
            // `list` gets K nested walks. No in-tree provider does (plugin-go's
            // `list` calls only `states_under`), but it is a constraint on the
            // plugin surface, not an accident of the current callers — and it is
            // enforced (the executor above is `for_list`, so its `query()`
            // refuses), not just documented here.
            let per_pkg = futures::stream::iter(pkgs.into_iter()
                // Ends the source when abandoning, so the drain joins only the
                // <=K tasks already spawned instead of spawning one per remaining
                // package — see `Engine::query`.
                .take_while(enclose!((stop) move |_| !stop.load(std::sync::atomic::Ordering::Relaxed)))
                .map(|pkg_str| {
                let pkg = PkgBuf::from(pkg_str.as_str());

                // No package-scope prune here, same as `Engine::query`:
                // `packages()` above already answers within `m`'s scope
                // regardless of what the provider did with the prefix hint, so
                // no package reaching this point can be rejected on its path
                // alone.
                //
                // Spawned here, not through a later `.map()` — see `Engine::query`.
                hcore::hmemoizer::spawn_with_cycle_ctx(
                    enclose!((engine, rs, executor, stop, extra_skip) async move {
                        // See `Engine::query`: an abandoning walk stops evaluating
                        // packages it has not started, so the drain below costs a
                        // cheap poll per remaining package rather than a package
                        // evaluation each. `Err`, never `Ok(vec![])` — this sequence
                        // is `pluginquery`'s `deps` and is folded in order into a def
                        // hash, so a short answer would hash a truncated graph.
                        if rs.ctoken().is_cancelled()
                            || stop.load(std::sync::atomic::Ordering::Relaxed)
                        {
                            return Err(anyhow::Error::new(CancelledError));
                        }
                        let mut candidates: Vec<Candidate> = Vec::new();
                        let states = Arc::clone(&engine).probe_segments(&rs, &pkg).await?;

                        for (lister, provider) in engine.providers.iter().enumerate() {
                            if rs.skip_providers.contains(&provider.name)
                                || extra_skip.iter().any(|n| n == &provider.name)
                            {
                                continue;
                            }
                            // Collect list results eagerly (non-Send iterator dropped before next await).
                            let list_iter = provider
                                .provider
                                .list(
                                    ListRequest {
                                        request_id: rs.request_id().to_string(),
                                        package: pkg.clone(),
                                        states: states
                                            .iter()
                                            .filter(|s| s.provider == provider.name)
                                            .cloned()
                                            .collect(),
                                        executor: Arc::clone(&executor),
                                    },
                                    rs.ctoken(),
                                )
                                .await?;
                            let raw: Vec<_> = list_iter.collect::<anyhow::Result<Vec<_>>>()?;

                            for item in raw {
                                if item.addr.package == pkg {
                                    candidates.push(Candidate {
                                        addr: item.addr,
                                        facts: item.facts,
                                        lister,
                                    });
                                }
                            }
                        }

                        anyhow::Ok(candidates)
                    }),
                )
            }))
            // One task per package — see the long note in `Engine::query`: as
            // plain futures the `PKG_EVAL_SLOTS` permit holders would be
            // unpollable while this walk's consumer awaits the `MatchShrug` arm,
            // and the consumer would then queue behind them on the same
            // semaphore.
            .buffered(crate::engine::fanout::discovery_concurrency())
            .map(|joined| match joined {
                Ok(res) => res,
                Err(e) => Err(anyhow::Error::new(e).context("package discovery task panicked")),
            });
            tokio::pin!(per_pkg);

            // A listed No drops a candidate without `get`; a listed Yes takes
            // exactly the shrug path — `get_spec`, then the matcher on that
            // spec, then the def if the spec shrugs — so a fact can shape this
            // dep set only by removing from it. A Yes is never trusted here:
            // the walk may skip a provider (`skip_providers`,
            // `exclude_provider`) that `get_spec` still asks first, so the
            // lister need not be the resolver. The same gap holds for a No,
            // and is an accepted exemption (user, 2026-10-06): a non-resolver's
            // listed No can drop a dep when the resolver is excluded; `heph
            // validate`'s `NotResolver` report gates it. Trust changes verdicts,
            // never the sequence: the candidates stay package-major,
            // provider-minor, in list order, duplicates included, because that
            // sequence is folded in order into the consumer's def hash. No trust
            // marker joins the hash — the dep list already is in it.
            //
            // A family (I2) the matcher does not name is no dep: it
            // is skipped as every multi-target selection skips one, on its
            // listed `family` fact when that is trusted and known, else on its
            // spec's meta. Like a listed No, a listed `family: true` only
            // removes from the dep set; a wrong `false` keeps a family, whose
            // build then refuses with `FamilyUnbound`. Listings are reconciled
            // for that fact only in a package where one says `true`
            // ([`FamilyListing`]).
            let trusts = rs.listed_facts_trust().trusts();
            let trusted = trusts && m.reads_listed_facts();
            let mut result = Vec::new();
            loop {
                let mut candidates = match per_pkg.next().await {
                    None => break,
                    Some(Ok(candidates)) => candidates,
                    // Never `?` straight out — returning drops `per_pkg` with up
                    // to K-1 package *tasks* still running, each holding an
                    // `Arc<RequestState>` it releases only when it finishes. See
                    // `Engine::query` for why late deregistration races
                    // `drain_bg`.
                    Some(Err(e)) => {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        while per_pkg.next().await.is_some() {}
                        return Err(e);
                    }
                };
                let family_listing = if trusts && !trusted {
                    FamilyListing::of(&candidates)
                } else {
                    FamilyListing::Unknown
                };
                let reconciled = trusted || family_listing == FamilyListing::Reconcile;
                if reconciled {
                    engine.count_listing_merge();
                    reconcile_by_name(&mut candidates);
                }
                for Candidate { addr, facts, .. } in candidates {
                    let by_addr = m.matches_addr(&addr);
                    let verdict = match by_addr {
                        MatchResult::MatchShrug if trusted => m.matches_listed(&addr, &facts),
                        decided => decided,
                    };
                    match verdict {
                        MatchResult::MatchYes if by_addr == MatchResult::MatchYes => {
                            let listed_family = if reconciled {
                                facts.family()
                            } else {
                                family_listing.unreconciled()
                            };
                            let family = m.names_addr(&addr).then_some(false).or(listed_family);
                            let family = match family {
                                Some(family) => family,
                                None => spec_is_family(&engine, &rs, &addr).await,
                            };
                            if family {
                                tracing::debug!(
                                    addr = %addr.format(),
                                    "a family: skipped by a query target"
                                );
                            } else {
                                result.push(addr);
                            }
                        }
                        MatchResult::MatchNo => {}
                        // A listed Yes or a shrug: resolve.
                        MatchResult::MatchYes | MatchResult::MatchShrug => {
                            match resolved_match(&engine, &rs, m, &addr).await {
                                Ok(true) => result.push(addr),
                                Ok(false) => {}
                                // Same as the `Some(Err(e))` arm above: join
                                // the package tasks before returning.
                                Err(e) => {
                                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                    while per_pkg.next().await.is_some() {}
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
            }

            Ok(result)
        })
    }
}

/// Whether a query-target candidate that neither its addr nor a listed No
/// decided matches `m`: by its resolved spec, then by its def if the spec
/// shrugs. `Ok(false)` for a candidate that was never there (not found, or
/// its target refuses its args) or that cycles back to the query's caller.
///
/// Resolving here is a speculative inspection, not a dependency: a
/// speculative rs means a rejected candidate leaves no edge in the shared dep
/// DAG (an edge would close a false cycle later). One chain at a time *within
/// a walk* — see the note above the fan-out in `EngineProviderExecutor::query`.
async fn resolved_match(
    engine: &Arc<Engine>,
    rs: &RequestState,
    m: &Matcher,
    addr: &Addr,
) -> anyhow::Result<bool> {
    let spec_rs = rs.speculative();
    let spec = match Arc::clone(engine).get_spec(spec_rs.clone(), addr).await {
        Ok(spec) => spec,
        Err(e) if downcast_chain_ref::<TargetNotFoundError>(&e).is_some() => return Ok(false),
        // Its target refuses its args: never there either (`skip_unresolvable`).
        Err(e) if crate::engine::params::refused_arg(addr, &e).is_some() => return Ok(false),
        // Cycle means this target depends (transitively) on the current query
        // caller. It cannot be a dep of the caller — skip it rather than error.
        Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => return Ok(false),
        Err(e) => return Err(e),
    };
    let family = spec
        .meta
        .as_deref()
        .is_some_and(hplugin::provider::TargetMeta::is_family);
    // A family the matcher does not name is no dep (I2), whatever its spec
    // matches; a named one is, and its build refuses it.
    if family && !m.names_addr(addr) {
        tracing::debug!(addr = %addr.format(), "a family: skipped by a query target");
        return Ok(false);
    }
    match crate::engine::matcher_spec::match_spec(m, &spec) {
        MatchResult::MatchYes => Ok(true),
        MatchResult::MatchNo => Ok(false),
        // A family has no def to decide on (I2). It is named (an unnamed one
        // returned above), so it is a dep and its build refuses it, as in
        // `Engine::query`.
        MatchResult::MatchShrug if family => Ok(true),
        MatchResult::MatchShrug => {
            let def = match Arc::clone(engine).get_def(spec_rs, addr).await {
                Ok(def) => def,
                // Same as for the spec: a cycle back to the caller is no dep.
                Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => return Ok(false),
                Err(e) => return Err(e),
            };
            Ok(
                crate::engine::matcher_target::match_target(m, &spec, &def.target_def)
                    == MatchResult::MatchYes,
            )
        }
    }
}

/// Whether a query-target candidate its addr selected is a family, when no
/// listed fact said: its spec's meta, resolved speculatively as
/// [`resolved_match`] does. A candidate that does not resolve here (one
/// never there, a cycle back to the caller, any failure) is no family: it
/// stays in the dep set as it did before families, and its build reports
/// whatever is wrong with it.
/// The declared endpoints' names for an error: `` `a`, `b` ``, or "no
/// endpoints".
pub(crate) fn declared_names(declared: &[hplugin::provider::EndpointSpec]) -> String {
    if declared.is_empty() {
        return "no endpoints".to_owned();
    }
    let names: Vec<String> = declared.iter().map(|e| format!("`{}`", e.name)).collect();
    format!("only {}", names.join(", "))
}

/// The declared output paths of an endpoint's `program` dep, in the output
/// group its `deps` reference selects (`group`, or every group): the one
/// file the `get_def` check requires, and the path `--prepare` stages it at.
pub(crate) fn program_outputs<'a>(
    pdef: &'a TargetDef,
    group: Option<&str>,
) -> Vec<&'a hplugin::driver::targetdef::path::Content> {
    pdef.outputs
        .iter()
        .filter(|o| group.is_none_or(|g| g == o.group))
        .flat_map(|o| o.paths.iter().map(|p| &p.content))
        .collect()
}

async fn spec_is_family(engine: &Arc<Engine>, rs: &RequestState, addr: &Addr) -> bool {
    match Arc::clone(engine).get_spec(rs.speculative(), addr).await {
        Ok(spec) => spec
            .meta
            .as_deref()
            .is_some_and(hplugin::provider::TargetMeta::is_family),
        Err(e) => {
            tracing::debug!(
                addr = %addr.format(),
                error = %e,
                "query target candidate did not resolve; kept, not a family"
            );
            false
        }
    }
}

pub struct ExtendedTargetDef {
    pub target_def: Arc<TargetDef>,
    pub applied_transitive: Option<Sandbox>,
    /// Registry name of the driver that produced `target_def`. Folded into
    /// `hashin` so swapping drivers under the same addr invalidates cache —
    /// even if the produced `TargetDef` bytes happen to match.
    pub driver: String,
    /// Who declared each input merged from the deps' `transitive`, recorded
    /// as `collect_transitive_deps` merged it; read by a failure of that
    /// input. Empty, allocating nothing, for a def that merged none.
    ///
    /// Beside `target_def`, never in it: no driver sees it, and
    /// [`Engine::hashin`] reads `driver`, `target_def.hash` and the deps'
    /// hashouts, never this.
    pub(crate) merged_transitives: MergedTransitives,
}

/// Aggregate of a multi-target fanout. `errors` is non-empty only when the
/// request was started with `Engine::new_state_with_fail_fast(false)`; with
/// fail-fast (default), the first error short-circuits `Engine::result` and
/// `errors` stays empty.
#[derive(Default)]
pub struct BatchResult {
    pub ok: Vec<Arc<EResult>>,
    pub errors: Vec<(Addr, anyhow::Error)>,
    /// The families the selection skipped (I2): matched, but not built.
    pub families_skipped: usize,
    /// The least of those, by package, name and args: the one an empty
    /// selection names when it says how to run a family. `None` when none
    /// was skipped.
    pub first_family: Option<Addr>,
}

/// Whether `a` sorts before `b`: by package, name, then args. Stable across
/// runs, unlike the order a concurrent walk finds them in.
fn addr_before(a: &Addr, b: &Addr) -> bool {
    (a.package.as_str(), a.name.as_str(), &a.args) < (b.package.as_str(), b.name.as_str(), &b.args)
}

// `EResult` + `ArtifactMeta` now live in the `heph-plugin` contract crate (the
// Driver/Provider trait surface returns them); re-exported here so
// `crate::engine::result::EResult` keeps resolving across the engine + plugins.
pub use hplugin::eresult::{ArtifactMeta, EResult};

/// A cache-backed artifact paired with the read lock guarding its cache entry.
/// Delegates every [`Content`] method to the inner artifact; the guard is held
/// purely for RAII, so the cache entry cannot be overwritten/deleted while any
/// handle to it (here, or cloned into a dependent's sandbox input) is alive. The
/// lock releases when the last `Arc<dyn Content>` for the entry drops.
///
/// **Every method must be forwarded**, including the ones with a working
/// default. This wrapper sits on *every* cacheable result artifact, so a method
/// left to its default is that method's fast path switched off product-wide,
/// with the inner artifact's implementation dead and nothing to see: `file_path`
/// silently answered `None` for on-disk cache blobs (the stable-ABI seam then
/// streamed them chunk-by-chunk instead of opening the file) and `entry_paths`
/// silently fell back to a byte-reading `walk` instead of the tar header scan.
/// `missing_trait_methods` on the impl below makes that a compile error rather
/// than a comment nobody reads — a doc cannot fail a build, and this exact
/// omission survived two `Content` methods being added.
///
/// [`file_path`](Content::file_path) is safe to forward for the same reason it
/// needs the guard: cache GC deletes a revision only under that revision's
/// *write* lock (`Engine::gc_apply`, `Engine::try_trim_after_write`), which
/// cannot be taken while this read guard is alive — so the path stays valid for exactly as
/// long as this artifact does, which is the contract `Content::file_path`
/// states. Handing the bare `PathBuf` further out than the artifact would break
/// that; the one consumer (`HostArtifactContent::path`) opens it while still
/// holding the `Arc<dyn Content>`, and the open fd pins the inode thereafter.
struct GuardedArtifact {
    inner: Arc<dyn Content>,
    _lock: Arc<ResultReadGuard>,
}

#[deny(
    clippy::missing_trait_methods,
    reason = "this wrapper must forward every Content method; a default here \
              silently disables that method's fast path for every cached artifact"
)]
impl Content for GuardedArtifact {
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        self.inner.reader()
    }
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        self.inner.walk()
    }
    fn hashout(&self) -> anyhow::Result<String> {
        self.inner.hashout()
    }
    fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
        self.inner.entry_paths()
    }
    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        self.inner.seekable_reader()
    }
    fn byte_size(&self) -> Option<u64> {
        self.inner.byte_size()
    }
    fn file_path(&self) -> Option<std::path::PathBuf> {
        self.inner.file_path()
    }
    fn origin(&self) -> Option<hcore::hartifactcontent::Origin> {
        self.inner.origin()
    }
}

/// One produced output of a target as it travels the result pipeline: an opaque
/// [`Content`] handle plus the group/type metadata that [`build_eresult`] and
/// codegen write-back need. The content is either a cache-backed [`CacheArtifact`]
/// (the normal stored/packed path) or a zero-copy passthrough — e.g. an
/// `@heph/fs:file` source file that never entered the local cache, carried as
/// its raw [`OutputArtifact`](outputartifact::OutputArtifact). Passthrough
/// artifacts skip [`Engine::cache_locally`] entirely, so they are never of type
/// `CacheArtifact`.
#[derive(Clone)]
pub struct ResultArtifact {
    pub content: Arc<dyn Content>,
    pub group: String,
    pub r#type: ManifestArtifactType,
}

impl ResultArtifact {
    /// Wrap a cache-backed artifact (the normal stored/packed output).
    fn from_cache(a: CacheArtifact) -> Self {
        Self {
            group: a.group.clone(),
            r#type: a.r#type.clone(),
            content: Arc::new(a),
        }
    }

    /// Wrap an artifact straight out of a run, never cached: the tars a
    /// failed `in_place` run's write-back carries
    /// ([`hplugin::error::FailureWriteBack`]), read over the tree while the
    /// failed sandbox still holds them.
    fn from_run(a: outputartifact::OutputArtifact) -> Self {
        Self {
            group: a.group.clone(),
            r#type: ManifestArtifactType::from(&a.r#type),
            content: Arc::new(a),
        }
    }

    /// Wrap a zero-copy passthrough output that skipped the local cache. The
    /// content reads the durable source file directly (no tar, no cache blob),
    /// and — because the file was never snapshotted into the cache — re-hashes
    /// it on consume and fails if it diverges from the hash recorded at
    /// input-hashing time. See [`PassthroughContent`].
    ///
    /// `is_passthrough` only ever flags a `Content::File` or a
    /// `Content::View`; any other variant reaching here is a producer bug, so
    /// it falls back to carrying the raw artifact rather than panicking.
    fn passthrough(a: outputartifact::OutputArtifact) -> Self {
        let group = a.group.clone();
        let r#type = ManifestArtifactType::from(&a.r#type);
        let content: Arc<dyn Content> = match a.content {
            outputartifact::Content::File(f) => Arc::new(PassthroughContent {
                source_path: f.source_path,
                out_path: f.out_path,
                x: f.x,
                expected: a.hashout,
            }),
            // Hand the view out directly rather than re-wrapping it in its
            // `OutputArtifact`: the `ViewContent` is already a full `Content`,
            // so consumers get its header-only `entry_paths` and its
            // data-forwarding `walk` instead of the enum's generic fallbacks.
            outputartifact::Content::View(v) => v.view,
            other => Arc::new(outputartifact::OutputArtifact {
                content: other,
                ..a
            }),
        };
        Self {
            group,
            r#type,
            content,
        }
    }
}

/// [`Content`] for a passthrough source-file artifact (e.g. `@heph/fs:file`):
/// referenced by path and read live on consume, never copied into the cache.
///
/// Because nothing snapshots the bytes, the workspace file could be modified
/// between when it was hashed (the value folded into the target's `hashin` cache
/// key) and when a consumer reads it here. The live bytes would then silently
/// diverge from the cache key, poisoning every downstream entry. To turn that
/// silent corruption into a hard, explicit failure, the bytes are re-hashed as
/// they stream through — no extra I/O, the consumer is reading them anyway — and
/// the digest is checked against the recorded `hashout` at EOF.
///
/// `seekable_reader`/`file_path` stay `None` (Content defaults): the FUSE
/// tar-index path is bypassed and every consumer materializes via `walk()`, so
/// the verifying reader is always on the materialization path.
pub(crate) struct PassthroughContent {
    source_path: String,
    out_path: String,
    x: bool,
    /// Hashout recorded when the target was hashed — for an `fs` source file
    /// the content hash bound to `out_path`, or a bare content hash from any
    /// other passthrough producer; the just-read bytes must still produce it
    /// (see [`VerifyingReader`]).
    expected: String,
}

impl PassthroughContent {
    /// The source file at `source_path`, presented as the entry `out_path`,
    /// verified against `expected` as it is read — what an approval notice
    /// reader opens a recorded source file as ([`crate::engine::approval`]).
    pub(crate) fn new(source_path: String, out_path: String, x: bool, expected: String) -> Self {
        Self {
            source_path,
            out_path,
            x,
            expected,
        }
    }

    fn verifying_reader(&self) -> anyhow::Result<VerifyingReader> {
        Ok(self.open()?.0)
    }

    /// Open the source once and read its size off the resulting handle.
    ///
    /// `fstat` on the open descriptor, not a second `stat` by path: this runs
    /// once per source file per materialization — the hottest walk in a build —
    /// so a path-based size lookup would pay a full second path resolution for
    /// a file already open in this function.
    fn open(&self) -> anyhow::Result<(VerifyingReader, u64)> {
        let file = std::fs::File::open(&self.source_path)
            .with_context(|| format!("open passthrough source '{}'", self.source_path))?;
        let size = file
            .metadata()
            .with_context(|| format!("stat passthrough source '{}'", self.source_path))?
            .len();
        Ok((
            VerifyingReader {
                inner: Box::new(file),
                hasher: Some(hwalk::ContentHasher::new()),
                x: self.x,
                expected: self.expected.clone(),
                source_path: self.source_path.clone(),
                out_path: self.out_path.clone(),
            },
            size,
        ))
    }
}

impl Content for PassthroughContent {
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        Ok(Box::new(self.verifying_reader()?))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let (reader, size) = self.open()?;
        let data: Box<dyn std::io::Read> = Box::new(reader);
        Ok(Box::new(std::iter::once(Ok(WalkEntry {
            path: std::path::PathBuf::from(&self.out_path),
            kind: WalkEntryKind::File {
                data,
                x: self.x,
                size,
            },
        }))))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.expected.clone())
    }

    fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
        // One file, at `out_path`: no need to open the source, as the
        // `walk`-based default would.
        Ok(vec![std::path::PathBuf::from(&self.out_path)])
    }

    fn origin(&self) -> Option<hcore::hartifactcontent::Origin> {
        Some(hcore::hartifactcontent::Origin::File {
            path: std::path::PathBuf::from(&self.source_path),
            out_path: self.out_path.clone(),
            x: self.x,
            hashout: self.expected.clone(),
        })
    }
}

/// A `Read` adapter that hashes the bytes it passes through and, at EOF, verifies
/// the digest matches the expected hashout — failing the read (and so the
/// consuming target) otherwise. The content digest is [`hwalk::file_hashout`]'s
/// by construction: both are an [`hwalk::ContentHasher`].
///
/// The recorded hashout takes one of two forms, and both are accepted: the
/// content hash bound to the artifact's `out_path` by [`hwalk::fs_entry_hashout`]
/// (what `@heph/fs:file` and `@heph/fs:glob` both record), or the bare content
/// hash (`passthrough` is a plugin-ABI field, so another driver may set it with
/// an unbound hash). Accepting either does not weaken the
/// check: both forms are a function of the bytes just read, so modified bytes
/// miss both — matching one by accident is an xxh3 collision, the same odds the
/// single-form check already rested on. `ContentFile` carries no field saying
/// which form it is, and adding one would change the plugin ABI for a check
/// that needs none.
struct VerifyingReader {
    inner: Box<dyn std::io::Read>,
    /// The content hashed so far; taken at EOF, so the check runs once.
    hasher: Option<hwalk::ContentHasher>,
    x: bool,
    expected: String,
    source_path: String,
    /// The artifact's `out_path`, for the path-bound (`fs` source file) form.
    out_path: String,
}

impl std::io::Read for VerifyingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 {
            // EOF: finalize and verify exactly once. A reader read to completion
            // (the materialization copy always is) triggers this; a partial read
            // that is dropped early simply does not verify.
            if let Some(hasher) = self.hasher.take() {
                let got = hasher.finish(self.x);
                if got != self.expected
                    && hwalk::fs_entry_hashout(&self.out_path, &got) != self.expected
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "passthrough source file '{}' was modified after it was hashed: \
                             content hash {got} no longer matches the {} recorded at \
                             input-hashing time — a source file changed mid-build",
                            self.source_path, self.expected
                        ),
                    ));
                }
            }
            return Ok(0);
        }
        if let (Some(hasher), Some(chunk)) = (&mut self.hasher, buf.get(..n)) {
            hasher.update(chunk);
        }
        Ok(n)
    }
}

/// Whether a produced output is a zero-copy passthrough that must skip the
/// local cache. Two shapes qualify, both on the uncached (`tmp`) path only:
///
/// * a `Content::File` its producer flagged as a durable source reference
///   (e.g. `@heph/fs:file`);
/// * a `Content::View` — a path-rewritten window onto another target's
///   artifact (the `group` driver's relocate/filter mode). Storing it would
///   duplicate every byte of the source for nothing; the source revision is
///   already cached, and the view is a few string operations to re-derive.
///
/// Both borrow bytes they do not own, which is exactly why a *cacheable*
/// revision is never a passthrough: it must own a durable copy, since the
/// borrowed source may change or vanish across runs.
fn is_passthrough(use_tmp_cache: bool, content: &outputartifact::Content) -> bool {
    use_tmp_cache
        && match content {
            outputartifact::Content::File(f) => f.passthrough,
            outputartifact::Content::View(_) => true,
            _ => false,
        }
}

/// The output groups a codegen target reconciles with the tree — every group with
/// at least one non-`None` codegen path, in either mode.
fn codegen_groups(def: &LinkedTargetDef) -> Vec<String> {
    use crate::engine::driver::targetdef::path::CodegenMode;

    def.target
        .outputs
        .iter()
        .filter(|o| {
            o.paths
                .iter()
                .any(|p| !matches!(p.codegen_tree, CodegenMode::None))
        })
        .map(|o| o.group.clone())
        .collect()
}

/// Appends a `--frozen` check's unified diff of one file, tree (`old`)
/// against generated (`new`), to `out`, each line with its op from the
/// diff itself. Git-style headers carry the path on the `---`/`+++` lines.
fn push_unified_diff(out: &mut hcore::failure::FrozenDiff, path_label: &str, old: &str, new: &str) {
    use hcore::failure::DiffOp;
    let diff = similar::TextDiff::from_lines(old, new);
    for (i, hunk) in diff.unified_diff().iter_hunks().enumerate() {
        if i == 0 {
            out.push(DiffOp::Header, format!("--- a/{path_label}"));
            out.push(DiffOp::Header, format!("+++ b/{path_label}"));
        }
        out.push(DiffOp::Header, hunk.header().to_string());
        for change in hunk.iter_changes() {
            let (op, marker) = match change.tag() {
                similar::ChangeTag::Equal => (DiffOp::Context, ' '),
                similar::ChangeTag::Delete => (DiffOp::Removed, '-'),
                similar::ChangeTag::Insert => (DiffOp::Added, '+'),
            };
            // A line of `from_lines` holds its own terminator; the line's
            // text does not.
            let value = change.value();
            let value = value.strip_suffix('\n').unwrap_or(value);
            let value = value.strip_suffix('\r').unwrap_or(value);
            out.push(op, format!("{marker}{value}"));
            if change.missing_newline() {
                out.push(DiffOp::Note, "\\ No newline at end of file");
            }
        }
    }
}

/// Whether a target declares `copy` and `in_place` codegen outputs.
fn codegen_modes(target: &crate::engine::driver::targetdef::TargetDef) -> (bool, bool) {
    use crate::engine::driver::targetdef::path::CodegenMode;

    (
        target
            .outputs
            .iter()
            .flat_map(|o| o.paths.iter())
            .any(|p| matches!(p.codegen_tree, CodegenMode::Copy)),
        has_in_place_output(&target.outputs),
    )
}

/// Whether any output path is `in_place` codegen.
///
/// The one test for "this target rewrites its own inputs": it doubles the GC
/// history, arms the write-back guard and registers the fixpoint, and those
/// three must agree.
fn has_in_place_output(outputs: &[crate::engine::driver::targetdef::Output]) -> bool {
    use crate::engine::driver::targetdef::path::CodegenMode;

    outputs
        .iter()
        .flat_map(|o| o.paths.iter())
        .any(|p| matches!(p.codegen_tree, CodegenMode::InPlace { .. }))
}

/// Whether any output path is codegen, in either mode: whether
/// [`codegen_groups`] is non-empty, without building it.
fn has_codegen_output(outputs: &[crate::engine::driver::targetdef::Output]) -> bool {
    use crate::engine::driver::targetdef::path::CodegenMode;

    outputs
        .iter()
        .flat_map(|o| o.paths.iter())
        .any(|p| !matches!(p.codegen_tree, CodegenMode::None))
}

/// Each codegen output group's declared mode (first non-`None` path wins).
fn codegen_group_modes(
    target: &crate::engine::driver::targetdef::TargetDef,
) -> rustc_hash::FxHashMap<&str, &crate::engine::driver::targetdef::path::CodegenMode> {
    use crate::engine::driver::targetdef::path::CodegenMode;

    let mut group_mode = rustc_hash::FxHashMap::default();
    for output in &target.outputs {
        if let Some(mode) = output
            .paths
            .iter()
            .map(|p| &p.codegen_tree)
            .find(|m| !matches!(m, CodegenMode::None))
        {
            group_mode.entry(output.group.as_str()).or_insert(mode);
        }
    }
    group_mode
}

/// A codegen entry's path as the index keys it: root-relative, normalised.
fn codegen_rel(root: &std::path::Path, path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    hwalk::codegen_index::normalize_rel(root, path)
        .map(std::borrow::Cow::into_owned)
        .with_context(|| format!("codegen output {} is outside the workspace", path.display()))
}

/// Write protocol step 1's input: what every `copy` entry of `cached` puts
/// in the tree, hashed from the bytes about to land, unchanged entries
/// included.
fn codegen_landings(
    target: &crate::engine::driver::targetdef::TargetDef,
    cached: &[ResultArtifact],
    root: &std::path::Path,
) -> anyhow::Result<Vec<hwalk::codegen_index::Landing>> {
    use crate::engine::driver::targetdef::path::CodegenMode;
    use hwalk::codegen_index::{Landing, LandingContent};
    use std::os::unix::ffi::OsStrExt as _;

    let group_mode = codegen_group_modes(target);
    let mut out = Vec::new();
    for artifact in cached {
        if artifact.r#type != ManifestArtifactType::Output
            || !matches!(
                group_mode.get(artifact.group.as_str()),
                Some(CodegenMode::Copy)
            )
        {
            continue;
        }
        let group = artifact.group.as_str();
        let walker = artifact
            .content
            .walk()
            .with_context(|| format!("walk codegen output for the index: {group}"))?;
        for entry in walker {
            let WalkEntry { path, kind } =
                entry.with_context(|| format!("read codegen entry for the index: {group}"))?;
            let content = match kind {
                WalkEntryKind::File { mut data, x, .. } => {
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut data, &mut bytes)
                        .with_context(|| format!("read generated file {path:?}"))?;
                    LandingContent::File {
                        hash: hwalk::bytes_hashout(&bytes, x),
                        x,
                    }
                }
                WalkEntryKind::Symlink { target } => LandingContent::Symlink {
                    target: target.as_os_str().as_bytes().to_vec(),
                },
            };
            out.push(Landing {
                path: codegen_rel(root, &path)?,
                output: group.to_string(),
                content,
            });
        }
    }
    Ok(out)
}

/// A target's current `copy` outputs, as a matcher over root-relative paths:
/// what settle asks before deleting a leftover heph wrote (J5), and what the
/// codegen commands ask before keeping or discarding a path.
#[derive(Debug)]
pub struct CopyOutputs {
    /// Output group names, indexed by the entries below.
    groups: Vec<String>,
    files: rustc_hash::FxHashMap<Vec<u8>, usize>,
    /// Each dir output's directory, with a trailing `/`.
    dirs: Vec<(Vec<u8>, usize)>,
    /// Compiled in the `glob` crate's dialect, the one the output collector
    /// expanded them in, so a path is an output here exactly when it was
    /// collected — a package like `app/[slug]` arrives escaped (`[[]slug[]]`),
    /// which is not even valid `wax`.
    globs: Vec<(glob::Pattern, usize)>,
    /// Each glob's literal prefix, unescaped (`app/[slug]/gen` for
    /// `app/[[]slug[]]/gen/**/*.txt`), with a trailing `/` unless it is empty.
    glob_roots: Vec<Vec<u8>>,
}

/// How the output collector's `glob::glob` walk matches: one component at a
/// time, so `*` and `?` never cross a `/`; dotfiles are not special.
const COPY_GLOB_MATCH: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

impl CopyOutputs {
    pub fn of(target: &crate::engine::driver::targetdef::TargetDef) -> anyhow::Result<Self> {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content};

        let mut out = Self {
            groups: Vec::new(),
            files: rustc_hash::FxHashMap::default(),
            dirs: Vec::new(),
            globs: Vec::new(),
            glob_roots: Vec::new(),
        };
        for output in &target.outputs {
            let group = out.groups.len();
            let mut any = false;
            for path in output
                .paths
                .iter()
                .filter(|p| matches!(p.codegen_tree, CodegenMode::Copy))
            {
                any = true;
                match &path.content {
                    Content::FilePath(p) => {
                        out.files.entry(p.as_bytes().to_vec()).or_insert(group);
                    }
                    Content::DirPath(p) => {
                        let mut d = p.trim_end_matches('/').as_bytes().to_vec();
                        d.push(b'/');
                        out.dirs.push((d, group));
                    }
                    Content::Glob(p) => {
                        let glob = glob::Pattern::new(p)
                            .with_context(|| format!("compile copy output glob {p}"))?;
                        // The literal prefix, unescaped: the directory the
                        // root-relative paths `below_root` gets spell it in.
                        let (prefix, _) = crate::engine::matcher_target::glob_split(p);
                        let mut root = prefix.into_owned().into_bytes();
                        if !root.is_empty() {
                            root.push(b'/');
                        }
                        out.glob_roots.push(root);
                        out.globs.push((glob, group));
                    }
                }
            }
            if any {
                out.groups.push(output.group.clone());
            }
        }
        Ok(out)
    }

    /// Whether the target declares any `copy` output at all.
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// The output group whose `copy` paths cover `rel`, if any.
    pub fn output_of(&self, rel: &[u8]) -> Option<&str> {
        let group = self
            .files
            .get(rel)
            .copied()
            .or_else(|| {
                self.dirs
                    .iter()
                    .find(|(d, _)| rel.starts_with(d))
                    .map(|(_, g)| *g)
            })
            .or_else(|| {
                let s = std::str::from_utf8(rel).ok()?;
                self.globs
                    .iter()
                    .find(|(g, _)| g.matches_with(s, COPY_GLOB_MATCH))
                    .map(|(_, g)| *g)
            })?;
        self.groups.get(group).map(String::as_str)
    }

    pub fn contains(&self, rel: &[u8]) -> bool {
        self.output_of(rel).is_some()
    }

    /// Whether the root-relative directory `dir` lies strictly below the
    /// root of a `copy` output: a dir output's directory, or a glob's literal
    /// prefix. The write-back may remove such a directory once deleting
    /// leftovers emptied it; a root itself, and a file output's directory,
    /// are never below one.
    pub fn below_root(&self, dir: &[u8]) -> bool {
        self.dirs.iter().any(|(d, _)| dir.starts_with(d))
            || self.glob_roots.iter().any(|r| dir.starts_with(r))
    }
}

/// What one pass of [`Engine::materialize_codegen_tree`] may do.
struct CodegenWrite<'a> {
    /// Diff against the tree instead of writing.
    frozen: bool,
    /// The `copy` entries to write (root-relative), as the write protocol
    /// selected them; `None` for every entry (the frozen check compares all).
    copy_writes: Option<&'a rustc_hash::FxHashSet<Vec<u8>>>,
    /// What the `in_place` guard reads. `None` only for a target with no
    /// `in_place` group.
    snapshot: Option<&'a hwalk::codegen_index::Snapshot>,
}

/// Runs `create`, which makes the entry at `dest`, after creating `dest`'s
/// parent directory. A write-back removes the directories its deletions left
/// empty, and with overlapping `copy` outputs another target's write-back can
/// remove this parent between the two steps: `create` then finds no
/// directory, so the parent is created again and `create` retried once.
fn create_in_dir(
    dest: &std::path::Path,
    mut create: impl FnMut() -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let mkdir = || -> anyhow::Result<()> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir for {dest:?}"))?;
        }
        Ok(())
    };
    mkdir()?;
    match create() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            mkdir()?;
            Ok(create()?)
        }
        r => Ok(r?),
    }
}

/// The in-place guard (spec: Readers): an `in_place` target leaves a path
/// the codegen index records as another target's (`Generated` or
/// `Modified`) to its owner, and refuses one recorded for itself — a
/// `copy` output it now claims to rewrite in place. `true`: skip the path.
fn in_place_skips(
    snap: Option<&hwalk::codegen_index::Snapshot>,
    addr: &str,
    rel: &[u8],
) -> anyhow::Result<bool> {
    let Some(snap) = snap else { return Ok(false) };
    let st = snap.status(rel, &hwalk::codegen_index::LookupMeta::point(false))?;
    let Some(row) = st.row.filter(|_| st.kind.is_excluded()) else {
        return Ok(false);
    };
    if row.addr != addr {
        return Ok(true);
    }
    let path = String::from_utf8_lossy(rel);
    anyhow::bail!(
        "{path} is recorded as a `copy` output of {addr}, which now rewrites it in place; \
         run heph tool codegen keep {path} to make it a source file first"
    )
}

/// The write-back hints (spec: Write-back hints): written paths no section
/// line covers, and the one-time hint for a workspace with no section.
fn write_back_hints(addr: &str, outside_section: usize, no_section_hint: bool) -> Vec<String> {
    let mut out = Vec::new();
    if outside_section > 0 {
        let files = if outside_section == 1 {
            "file"
        } else {
            "files"
        };
        let verb = if outside_section == 1 { "is" } else { "are" };
        out.push(format!(
            "{outside_section} {files} written by {addr} {verb} not in the heph section of \
             .gitignore; until heph tool codegen gitignore runs, other checkouts and CI will \
             treat them as source."
        ));
    }
    if no_section_hint {
        out.push(
            "this workspace's .gitignore has no heph section: run heph tool codegen gitignore \
             so every checkout excludes the files codegen targets write"
                .to_string(),
        );
    }
    out
}

/// The `@heph/fs` addrs covering every `codegen = in_place` output path. Same
/// path→addr mapping `expand::synthesized_fs_inputs` uses
/// ([`hbuiltins::pluginfs::output_fs_addr`]), so a declared in_place output and
/// the input that reads it land on the same addr. Fails on an output glob with
/// no fs glob spelling.
fn in_place_fs_addrs(
    outputs: &[crate::engine::driver::targetdef::Output],
) -> anyhow::Result<rustc_hash::FxHashSet<Addr>> {
    use crate::engine::driver::targetdef::path::CodegenMode;

    outputs
        .iter()
        .flat_map(|o| o.paths.iter())
        .filter(|p| matches!(p.codegen_tree, CodegenMode::InPlace { .. }))
        .map(|p| {
            hbuiltins::pluginfs::output_fs_addr(&p.content)
                .with_context(|| format!("reading in_place output {} as an fs input", p.content))
        })
        .collect()
}

/// The hashed inputs of a target that read one of its `in_place` outputs (see
/// [`in_place_fs_addrs`]). An in_place output the target never read is not
/// something it transformed, so it is not watched.
fn in_place_watched_inputs(
    outputs: &[crate::engine::driver::targetdef::Output],
    inputs: &[crate::engine::driver::targetdef::Input],
) -> anyhow::Result<Vec<Addr>> {
    let guarded = in_place_fs_addrs(outputs)?;
    if guarded.is_empty() {
        return Ok(Vec::new());
    }
    Ok(inputs
        .iter()
        .filter(|i| i.hashed && guarded.contains(&i.r#ref.r#ref))
        .map(|i| i.r#ref.r#ref.clone())
        .collect())
}

/// The root-relative paths a codegen write-back moved, each mapped to the
/// content hashout ([`hwalk::bytes_hashout`]) of what it wrote there, or
/// `None` for a recreated symlink. See [`Engine::materialize_codegen_tree`].
type WrittenPaths = rustc_hash::FxHashMap<std::path::PathBuf, Option<String>>;

/// What [`Engine::materialize_codegen_on_failure`] did.
#[derive(Debug, Default)]
pub(crate) struct WriteBackOnFailure {
    /// For the failure box: the paths written, or why none were. `None` when
    /// the target has no write-back on failure, or there was nothing to do.
    pub fixes: Option<hplugin::error::FailureFixes>,
    /// One line to join to the tool's error: the moved-source guard's refusal
    /// (I5), or why the write failed (I7).
    pub error: Option<hplugin::error::FixesNotWrittenWhy>,
}

impl WriteBackOnFailure {
    /// The write-back failed (I7): the error line, and `WriteFailed` in the
    /// fixes, so a streamed run's failure still says so (U43).
    fn write_failed(e: &anyhow::Error) -> Self {
        Self {
            fixes: Some(hplugin::error::FailureFixes::NotWritten(
                hplugin::error::FixesNotWritten::WriteFailed,
            )),
            error: Some(hplugin::error::FixesNotWrittenWhy::WriteFailed(
                hplugin::error::error_frames(e),
            )),
        }
    }
}

/// The moved-source guard's refusal (I5): an `in_place` source changed while
/// the run read it. Typed so a failed run's write-back can tell it from the
/// guard failing to run at all — listing the inputs, re-reading one, a
/// cancellation — which is a failed write (I7), not a moved source.
#[derive(Debug)]
struct MovedSourceError(String);

impl std::fmt::Display for MovedSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MovedSourceError {}

/// What a failed run's write-back single flight did, when this frame's
/// closure is the one that ran. See
/// [`Engine::materialize_codegen_on_failure`].
#[derive(Debug)]
enum FailureWriteBackRan {
    Written(WrittenPaths),
    /// The moved-source guard refused.
    Refused(anyhow::Error),
    /// The guard could not run, or the write failed.
    Failed(anyhow::Error),
}

impl FailureWriteBackRan {
    /// The guard's error: a refusal only when a source really moved.
    fn from_guard(e: anyhow::Error) -> Self {
        if e.downcast_ref::<MovedSourceError>().is_some() {
            Self::Refused(e)
        } else {
            Self::Failed(e)
        }
    }

    /// `root` is the workspace root the fixes were written under; `scrub`
    /// is what the `warn` of a failed write is scrubbed of (P21).
    fn report(
        &self,
        addr: &Addr,
        root: &std::path::Path,
        scrub: &crate::engine::failure_record::Scrub,
    ) -> WriteBackOnFailure {
        use hplugin::error::{FailureFixes, FixesNotWritten};
        match self {
            Self::Written(written) => {
                let mut paths: Vec<String> = written
                    .keys()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                paths.sort_unstable();
                WriteBackOnFailure {
                    fixes: Some(FailureFixes::Written {
                        root: root.to_path_buf(),
                        paths,
                        list: None,
                    }),
                    error: None,
                }
            }
            Self::Refused(e) => WriteBackOnFailure {
                fixes: Some(FailureFixes::NotWritten(FixesNotWritten::MovedSource)),
                error: Some(hplugin::error::FixesNotWrittenWhy::Refused(
                    hplugin::error::error_frames(e),
                )),
            },
            Self::Failed(e) => {
                log_write_back_failed(addr, e, scrub);
                WriteBackOnFailure::write_failed(e)
            }
        }
    }
}

/// A failed run's write-back failed: the scrubbed line at `warn`, the raw
/// chain at `debug` only (P21).
fn log_write_back_failed(
    addr: &Addr,
    e: &anyhow::Error,
    scrub: &crate::engine::failure_record::Scrub,
) {
    tracing::warn!(
        addr = %addr,
        error = %crate::engine::failure_record::log_line(e, scrub),
        "in_place write-back on failure"
    );
    tracing::debug!(addr = %addr, error = %format!("{e:#}"), "in_place write-back on failure (raw)");
}

/// An `@heph/fs` input's per-path hashouts in the form a dependent's `hashin`
/// folds them (see `Engine::input_hashout`): sorted, comma-joined.
fn joined_sorted_hashouts(entries: &rustc_hash::FxHashMap<std::path::PathBuf, String>) -> String {
    let mut hashouts: Vec<&str> = entries.values().map(String::as_str).collect();
    hashouts.sort_unstable();
    hashouts.join(",")
}

/// Why [`Engine::fixpoint_describes_this_run`] refused to file a recomputed
/// fixpoint key: what differed, in which input, at which path.
#[derive(Debug)]
struct FixpointRefusal {
    kind: FixpointRefusalKind,
    /// The input that differed; `None` for a whole-target reason.
    input: Option<Addr>,
    /// The file that differed, for an `@heph/fs` input.
    path: Option<std::path::PathBuf>,
}

#[derive(Debug)]
enum FixpointRefusalKind {
    /// The target's def (or driver) hashed differently on the recompute.
    DefChanged,
    /// The recompute expanded a different set of hashed inputs.
    InputSetChanged,
    /// A non-fs input's hashout, or an unwritten file's bytes, changed.
    Changed,
    /// A file the run read is gone.
    Removed,
    /// A file the run did not read appeared, and the write-back did not create it.
    Appeared,
    /// A written file no longer holds the bytes the write-back put there.
    WrittenButDiverged,
    /// The write-back recreated a symlink, whose target bytes it cannot vouch for.
    WrittenSymlink,
    /// An `@heph/fs` input's per-path files do not add up to the hashout its
    /// dependent's `hashin` folds, so comparing them would prove nothing.
    EntriesInconsistent,
}

impl FixpointRefusal {
    fn target(kind: FixpointRefusalKind) -> Self {
        Self {
            kind,
            input: None,
            path: None,
        }
    }

    fn input(kind: FixpointRefusalKind, input: &Addr) -> Self {
        Self {
            kind,
            input: Some(input.clone()),
            path: None,
        }
    }

    fn file(kind: FixpointRefusalKind, input: &Addr, path: &std::path::Path) -> Self {
        Self {
            kind,
            input: Some(input.clone()),
            path: Some(path.to_path_buf()),
        }
    }
}

/// Build an [`EResult`] from produced artifacts, filtering by output group and
/// type. The artifacts are **unguarded**: this is the memoized form, and
/// [`guard_eresult`] attaches the read lock per caller (see [`GuardSlot`]).
fn build_eresult(
    produced: Vec<ResultArtifact>,
    artifacts_meta: Arc<[ArtifactMeta]>,
    outputs: &[String],
) -> EResult {
    // Support files are gated by the same rule the cached read path uses, so a
    // caller is handed the same set whether this revision was just built or read
    // back from the cache. Left ungated, a freshly-executed target would stage
    // support files into a caller that a cache hit would not.
    let support_needed = crate::engine::local_cache::support_files_needed_for(
        produced
            .iter()
            .any(|a| a.r#type == ManifestArtifactType::Output),
        outputs,
    );

    let mut artifacts: Vec<Arc<dyn Content>> = Vec::new();
    let mut support_artifacts: Vec<Arc<dyn Content>> = Vec::new();
    for a in produced {
        match a.r#type {
            ManifestArtifactType::Output if outputs.contains(&a.group) => artifacts.push(a.content),
            ManifestArtifactType::SupportFile if support_needed => {
                support_artifacts.push(a.content)
            }
            _ => {}
        }
    }
    EResult {
        artifacts,
        support_artifacts,
        artifacts_meta,
    }
}

/// One artifact as `ResultOutputs` counts it.
struct OutputRow<'a> {
    group: &'a str,
    r#type: &'a ManifestArtifactType,
    size: Option<u64>,
    hash: Option<String>,
}

fn result_artifact_output(a: &ResultArtifact) -> OutputRow<'_> {
    OutputRow {
        group: &a.group,
        r#type: &a.r#type,
        size: a.content.byte_size(),
        // Stored on every artifact that reaches here (a cache artifact's
        // manifest entry, a passthrough's expected hash): no read.
        hash: a.content.hashout().ok(),
    }
}

/// `ResultOutputs`' groups: the `Output` artifacts by group, in name order.
/// A group of one artifact carries its hash; sizes add up, unknown if any is.
fn summarize_outputs<'a>(
    rows: impl Iterator<Item = OutputRow<'a>>,
) -> Vec<hcore::events::OutputGroupSummary> {
    let mut groups: std::collections::BTreeMap<&str, hcore::events::OutputGroupSummary> =
        std::collections::BTreeMap::new();
    for row in rows.filter(|r| *r.r#type == ManifestArtifactType::Output) {
        match groups.entry(row.group) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(hcore::events::OutputGroupSummary {
                    group: row.group.to_owned(),
                    size: row.size,
                    hash: row.hash,
                    artifacts: 1,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                let g = o.get_mut();
                g.size = g.size.zip(row.size).map(|(a, b)| a.saturating_add(b));
                g.hash = None;
                g.artifacts = g.artifacts.saturating_add(1);
            }
        }
    }
    groups.into_values().collect()
}

/// A caller's copy of a memoized `eresult`, every artifact carrying `read` —
/// the read lock on the revision — for as long as that artifact is alive.
fn guard_eresult(eresult: &EResult, read: &Arc<ResultReadGuard>) -> EResult {
    let wrap = |content: &Arc<dyn Content>| -> Arc<dyn Content> {
        Arc::new(GuardedArtifact {
            inner: Arc::clone(content),
            _lock: Arc::clone(read),
        })
    };
    EResult {
        artifacts: eresult.artifacts.iter().map(wrap).collect(),
        support_artifacts: eresult.support_artifacts.iter().map(wrap).collect(),
        artifacts_meta: Arc::clone(&eresult.artifacts_meta),
    }
}

/// Stamp the codegen-provenance xattr on a written-back `copy` output. Set
/// only, never read by the engine (the codegen index decides exclusion); kept
/// until v1.1.0 so a rollback still sees its stamps, and best effort: a
/// filesystem without extended attributes loses nothing the index needs.
fn stamp_codegen_xattr(path: &std::path::Path, value: &str) -> anyhow::Result<()> {
    if let Err(e) = xattr::set(path, hbuiltins::pluginfs::CODEGEN_XATTR, value.as_bytes()) {
        tracing::debug!(path = %path.display(), error = %e, "codegen xattr not set");
    }
    Ok(())
}

pub type InteractiveInner = Box<
    dyn for<'io> FnOnce(
            Option<&'io mut (dyn tokio::io::AsyncRead + Send + Sync + Unpin)>,
            Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
            Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
            // Live window sizes, for a build target's `--shell` (see
            // `RunRequest::winsize`). In-process only.
            Option<crate::engine::driver::WinSizeReceiver>,
        ) -> futures::future::BoxFuture<'io, anyhow::Result<RunEnd>>
        + Send,
>;

/// What an [`InteractiveInner`] tells the wrapper that ran it, once the run
/// returned and before the wrapper hands the terminal back.
///
/// `exec_failure` is set when the run's process failed (an exit, a signal, a
/// timeout; never a stop): the addr, the exit and the timeout as the
/// failure's record will hold them, and nothing else. A wrapper whose run
/// streamed prints its one line from it while it still holds the terminal
/// (`✗ //t · exit status 1 · heph log //t`, D6.1c), and every renderer
/// leaves that failure's box out ([`hcore::failure::FailureRecord::told_streamed`]),
/// telling only what failed after the exit, in lines of its own (U43).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunEnd {
    pub exec_failure: Option<Box<hcore::failure::FailureRecord>>,
}

/// What an [`InteractiveWrapper`] reports about the run it wrapped.
///
/// `streamed` is a fact about the bytes, never about the target: the wrapper
/// wrote at least one byte of the target's output to a terminal. A target
/// that printed nothing, or whose output went to a file or a pipe, did not
/// stream, however it was requested (D6.1). It reaches no hash (E9).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalUse {
    pub streamed: bool,
}

pub type InteractiveWrapper = Arc<
    dyn Fn(InteractiveInner) -> futures::future::BoxFuture<'static, anyhow::Result<TerminalUse>>
        + Send
        + Sync,
>;

#[derive(Default, Clone)]
pub struct ResultOptions {
    pub force: bool,
    pub shell: bool,
    pub interactive: Option<InteractiveWrapper>,
    /// `--frozen`: verify codegen targets' generated output matches the tree
    /// without writing. A mismatch surfaces a [`FrozenCheckError`].
    pub frozen: bool,
    /// `--no-scratch`: run every scratch cache against a fresh, empty directory
    /// instead of its stored contents. **Deletes nothing** — the stored cache is
    /// not touched, read or emptied, and a later ordinary build finds it exactly
    /// as it left it.
    ///
    /// A request option and not engine config, for the same reason `force` is:
    /// it is something you do to *one run* to check a target, never a state a
    /// workspace sits in. One engine can serve an audit request and an ordinary
    /// one, and the flag has a single source of truth.
    ///
    /// **Implies `force`**, and the implication is applied in the engine rather
    /// than at each call site so no command can forget it. It has to hold: the
    /// point is to check that a target produces the same outputs without its
    /// carried-over state, and a cached result was produced *with* it. Serving
    /// one back would make the audit vacuous — it would pass by reading exactly
    /// the answer it is supposed to be re-deriving. Note this changes no cache
    /// key: scratch never reaches `hashin`, so a divergence surfaces as a
    /// rebuilt-`hashout` mismatch rather than as two unrelated entries.
    pub no_scratch: bool,
    /// What [`Engine::result`]'s selector walk does with a candidate it cannot
    /// resolve. Read by `Engine::result` alone; a single-addr resolution has no
    /// walk. Defaults to [`Discovery::Complete`], today's all-or-nothing walk,
    /// so an API caller that does not ask for keep-going does not get a
    /// silently partial batch.
    pub discovery: Discovery,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OutputMatcher {
    None,
    All,
    Exact(Vec<String>),
}

struct ExecuteOptions<'a> {
    hashin: &'a String,
    /// Shared, not borrowed plainly: the memoizer closures below need owned,
    /// `'static` copies, and an `Arc::clone` is all that costs.
    spec: &'a Arc<TargetSpec>,
    def: &'a Arc<LinkedTargetDef>,
    force: bool,
    interactive: Option<InteractiveWrapper>,
    shell: bool,
    /// See [`ResultOptions::no_scratch`]. Not inert on the shared cell: it
    /// decides whether the execute below gets the stored cache or a throwaway
    /// directory.
    no_scratch: bool,
}

/// What [`Engine::probe_cache_manifest`] found for `(addr, hashin)` locally.
pub(crate) enum Probe {
    /// No manifest.
    Absent,
    /// A manifest whose declared host paths all exist, within its target's
    /// `max_age_local` if it has one: a local hit.
    Live(Arc<Manifest>),
    /// A manifest that may not be served: a miss with a reason. The manifest
    /// rides along so a re-run can tell whether its outputs differ from the
    /// entry it replaces.
    Stale {
        reason: StaleReason,
        manifest: Arc<Manifest>,
    },
}

/// Why a local entry is [`Probe::Stale`].
#[derive(Debug, Clone)]
pub(crate) enum StaleReason {
    /// A host path the entry declares is gone (I3, I5).
    HostPathGone { path: String },
    /// The entry is too old for its target's `max_age_local` (D17, D27).
    MaxAgeLocal {
        expired: crate::engine::max_age_local::Expired,
        max_age: hplugin::driver::MaxAgeLocal,
    },
}

impl StaleReason {
    /// The `CacheOutcome` miss's reason (D28).
    fn message(&self) -> String {
        match self {
            Self::HostPathGone { path } => crate::engine::host_paths::stale_reason(path),
            Self::MaxAgeLocal { expired, max_age } => {
                crate::engine::max_age_local::reason(expired, *max_age)
            }
        }
    }

    /// The gone host path, for `CacheOutcome.stale_host_path`.
    fn host_path(&self) -> Option<&str> {
        match self {
            Self::HostPathGone { path } => Some(path),
            Self::MaxAgeLocal { .. } => None,
        }
    }
}

/// I5, Decision 12: a stale entry's re-run whose outputs differ from those of
/// the entry it replaced is logged at `info` and named in the run summary
/// (`StaleOutputChanged`). Its dependents rebuild; a nix re-run of a pinned
/// ref is expected to come back unchanged, while one of an unlocked ref may
/// resolve it again and differ.
///
/// The log names each output group and kind whose entries moved (D8): what
/// a dependent's key reads, so what makes it rebuild.
fn report_stale_rebuild(
    rs: &RequestState,
    addr: String,
    path: &str,
    old: &Manifest,
    new: &[ArtifactMeta],
) {
    let was: Vec<ArtifactMeta> = old
        .artifacts
        .iter()
        .filter_map(|a| a.r#type.meta(a.hashout.clone(), a.group.clone()))
        .collect();
    let changed = crate::engine::key_record::changed_groups(&was, new);
    if changed.is_empty() {
        return;
    }
    let changed: Vec<String> = changed
        .iter()
        .map(|(group, kind)| format!("{}|{group}", kind.name()))
        .collect();
    tracing::info!(
        addr = %addr,
        path,
        changed = %changed.join(", "),
        "rebuilt a stale cache entry and its output changed: its dependents rebuild too"
    );
    rs.emit(crate::engine::event::BuildEventKind::StaleOutputChanged { addr });
}

/// Output-independent result of the per-addr lock dance, single-flighted by
/// `mem_locked_result` (keyed by `Addr` alone). Every `(outputs, is_top)`
/// memoizer cell of one addr awaits the same cell and shares its single riding
/// read, so two sibling computations can never both contend the non-reentrant
/// per-addr result lock — the self-deadlock this prevents.
pub(crate) struct LockedResolution {
    /// The riding read on this revision, shared by all callers — held only
    /// while some caller's artifacts are alive (see [`GuardSlot`]), never for
    /// the request's lifetime. `None` only for a shell run or a cache-off target
    /// (ephemeral artifacts, no long-lived read); a forced run of a cacheable
    /// target rewrote the durable entry and rides a read like any other.
    guard: Option<Arc<GuardSlot>>,
    /// `Some(full set)` when THIS cell produced the artifacts (cacheable execute,
    /// or the force/shell branch); [`build_eresult`] filters it to each caller's
    /// outputs. `None` on a pre-existing cache hit — callers then read only THEIR
    /// own outputs from the local cache under the shared `guard`, so a partial /
    /// remote cache pulls just the blobs each caller asked for rather than every
    /// output group (the lazy-pull invariant this preserves).
    executed: Option<Arc<ExecutedArtifacts>>,
    /// The parsed manifest of a pre-existing cache hit, captured once by the
    /// presence-probe and reused by every `(outputs, is_top)` caller in
    /// [`execute_and_cache`] — so each caller filters its own outputs from this
    /// shared manifest instead of re-reading + re-deserializing it from the cache
    /// backend. `Some` exactly when `executed` is `None` (a pre-existing hit);
    /// `None` on the execute / force / shell paths (no pre-existing manifest).
    manifest: Option<Arc<Manifest>>,
    /// `manifest`'s [`Manifest::artifacts_meta`], built once with it: the
    /// revision's contribution to its dependents' keys, shared by every caller
    /// rather than rebuilt per `(outputs, is_top)` cell. `Some` exactly when
    /// `manifest` is.
    manifest_meta: Option<Arc<[ArtifactMeta]>>,
    /// The remote revision this hit's blobs can be pulled from — resolved
    /// **lazily**, by the first caller that finds a blob it needs is not local.
    ///
    /// A locally-mirrored manifest names blobs that were never downloaded, so
    /// "is this revision still on a remote?" used to be answered eagerly by the
    /// presence-probe: one manifest GET plus one prefix LIST per addr per run,
    /// under the per-addr lock, to prove bytes were obtainable that — for an
    /// interior node of a cached graph — nobody was ever going to read. Deferring
    /// it to the first caller that actually wants bytes makes the hashout-only
    /// path free, and it makes a hashout-only build survive a remote outage
    /// outright (a tripped breaker answers "absent", which the eager probe turned
    /// into a miss and a rebuild).
    ///
    /// Initialized eagerly only where the answer is already in hand: `Some(rev)`
    /// when this cell mirrored the manifest off a remote itself, `None` when there
    /// is no manifest to serve (executed / force / shell).
    ///
    /// The cell is keyed by `Addr` alone, like the `LockedResolution` that holds
    /// it. Nothing per-caller may enter it: the value is a property of the
    /// revision ("where can its bytes be fetched from"), never of what one caller
    /// asked for — see [`Engine::locate_remote_revision`].
    remote: RemoteCell,
    /// Which tier this cell's `CacheOutcome` **announced** as a hit: `Some`
    /// only when that outcome was actually emitted. `None` when it executed,
    /// never consulted the cache, or hit under a hash-only request (which
    /// emits no outcome). Read by the rebuild branch of [`execute_and_cache`]
    /// to say which hit it takes back, so a `CacheHitRebuilt` never takes back
    /// a hit nobody announced.
    hit: Option<hcore::events::CacheHitKind>,
    /// Set by the first caller that rebuilds this hit, so `CacheHitRebuilt` is
    /// emitted once per addr per request however many `(outputs, is_top)`
    /// callers find the blobs gone. A swap, not a load-then-store: two callers
    /// race here. `Relaxed` is enough — the flag orders nothing but itself.
    rebuilt: std::sync::atomic::AtomicBool,
}

impl LockedResolution {
    /// Take the hit back, once: the hit tier the first time a caller calls this
    /// on a hit cell, `None` on every later call and on a cell that executed.
    fn take_rebuilt(&self) -> Option<hcore::events::CacheHitKind> {
        let was = self.hit?;
        (!self
            .rebuilt
            .swap(true, std::sync::atomic::Ordering::Relaxed))
        .then_some(was)
    }
}

/// One revision's riding read, as the per-request memoizers keep it: **weakly**.
///
/// A read guard protects a revision while its artifacts are in use, and only
/// then. The memoizers holding a resolution live as long as the request, and a
/// request can live as long as its process — a `heph run` of a server, an LSP,
/// a daemon. A strong guard in a memoized value would pin the revision for all
/// of that, blocking every `--force` rebuild and GC of it machine-wide long
/// after the last artifact was dropped. So the memoized side keeps a `Weak`,
/// and the strong guard lives only in the artifacts handed out
/// ([`GuardedArtifact`]): the read is released when the last one drops.
///
/// **No memoized value holds a strong guard, not even briefly.** A strong guard
/// parked in a cell "until its first claimer takes it" is a pin for the
/// request's lifetime whenever that claimer never comes — a fail-fast sibling
/// dropped mid-flight, a `mem_result` task aborted between its resolution and
/// its claim. Instead the strong guard leaves the memoizer *beside* the value,
/// through a [`Handoff`] owned by the caller that created the cell: the
/// computation stores the guard it ran under, and that caller takes it the
/// moment `once` returns. Nobody else can see it, and if that caller is gone
/// the hand-off is dropped with the finished computation. So the common path —
/// one caller resolves, then uses the result — never releases the read between
/// "resolved under it" and "artifacts carry it", and costs nothing extra.
///
/// Every other caller (one that joined an existing cell, or came back to it
/// later in the request) goes through [`hold`](Self::hold): it upgrades the
/// `Weak` when some guard from this slot is still alive — then the revision has
/// been read-locked continuously since it was validated, and nothing can have
/// changed it — and otherwise **re-acquires and revalidates**. While no read
/// was held, another process may have `clean`ed the revision (its blobs are
/// gone) or `--force`-rebuilt it (blobs are keyed by inputs, not content, so a
/// non-reproducible target leaves new bytes under the old key). Either would
/// make the memoized artifacts wrong, so the re-acquired read checks the
/// on-disk manifest still carries exactly the hashouts this request handed
/// out, and fails with [`RevisionChangedError`] when it does not. Hashouts, not
/// `created_at_nanos`: a reproducible rebuild wrote the same bytes and must
/// pass. Blob presence is not required — a matching manifest names the same
/// bytes, and a partial / remote-backed cache pulls them lazily as before.
///
/// The cost of that choice: a caller that finds the read lapsed pays a `flock`
/// plus one manifest read. That is the joiner whose creator already let go, and
/// the request that comes back to a target after dropping it — not the
/// resolve-then-use path, and never a meta-only edge (see
/// [`MemoResult::claim`]).
pub(crate) struct GuardSlot {
    addr: Addr,
    hashin: String,
    /// What the revision looked like when this request resolved it.
    resolved: Resolved,
    weak: parking_lot::Mutex<Weak<ResultReadGuard>>,
}

/// A strong read guard on its way out of a memoizer cell to the caller that
/// created the cell, outside the memoized value. See [`GuardSlot`].
type Handoff = Arc<parking_lot::Mutex<Option<Arc<ResultReadGuard>>>>;

/// The revision as this request resolved it, kept as the `Arc` the resolution
/// already holds — recording it costs nothing, and its hashouts are only
/// computed on the rare re-acquire ([`GuardSlot::hold`]).
enum Resolved {
    /// A pre-existing cache hit: the manifest the probe parsed.
    Hit(Arc<Manifest>),
    /// This request built it: what it produced.
    Executed(Arc<ExecutedArtifacts>),
}

impl Resolved {
    /// The hashouts handed out — every Output and SupportFile — sorted. The
    /// same set `artifacts_meta` carries, in either case.
    fn hashouts(&self) -> Vec<&str> {
        let mut out: Vec<&str> = match self {
            Resolved::Hit(manifest) => return manifest_hashouts(manifest),
            Resolved::Executed(ex) => ex.meta.iter().map(|m| m.hashout.as_str()).collect(),
        };
        out.sort_unstable();
        out
    }
}

/// A manifest's Output and SupportFile hashouts, sorted — what a dependent can
/// have folded into its key. Logs are excluded, as `artifacts_meta` excludes
/// them.
fn manifest_hashouts(manifest: &Manifest) -> Vec<&str> {
    let mut out: Vec<&str> = manifest
        .artifacts
        .iter()
        .filter(|a| a.r#type.reaches_dependents())
        .map(|a| a.hashout.as_str())
        .collect();
    out.sort_unstable();
    out
}

impl GuardSlot {
    /// The slot, and the strong guard to hand to the cell's creator.
    fn new(
        addr: &Addr,
        hashin: &str,
        resolved: Resolved,
        read: ResultReadGuard,
    ) -> (Arc<Self>, Arc<ResultReadGuard>) {
        let read = Arc::new(read);
        let slot = Arc::new(Self {
            addr: addr.clone(),
            hashin: hashin.to_owned(),
            resolved,
            weak: parking_lot::Mutex::new(Arc::downgrade(&read)),
        });
        (slot, read)
    }

    /// A strong read on the revision: one some caller still holds, else a fresh
    /// acquire, validated against what this request already handed out.
    async fn hold(
        &self,
        engine: &Engine,
        rs: &Arc<RequestState>,
    ) -> anyhow::Result<Arc<ResultReadGuard>> {
        if let Some(read) = self.weak.lock().upgrade() {
            return Ok(read);
        }
        let read = engine
            .acquire_with_notice(
                rs,
                &self.addr,
                Some(&self.hashin),
                engine.announce_if_blocked(
                    rs,
                    &self.addr,
                    engine
                        .result_lock()
                        .read(&self.addr, &self.hashin, rs.ctoken()),
                ),
            )
            .await
            .with_context(|| format!("re-acquiring read lock for {}", self.addr))?;
        // Under the new read: nothing can change the revision from here on, so
        // one check settles it for as long as this guard lives.
        self.validate(engine, rs).await?;
        let read = Arc::new(read);
        *self.weak.lock() = Arc::downgrade(&read);
        Ok(read)
    }

    /// Whether the revision on disk is still the one this request resolved.
    async fn validate(&self, engine: &Engine, rs: &RequestState) -> anyhow::Result<()> {
        let manifest = engine
            .read_manifest_blocking(rs.ctoken(), &self.addr, &self.hashin)
            .await
            .with_context(|| format!("revalidating {} {}", self.addr, self.hashin))?;
        let unchanged = manifest.is_some_and(|m| manifest_hashouts(&m) == self.resolved.hashouts());
        if unchanged {
            return Ok(());
        }
        Err(RevisionChangedError {
            addr: self.addr.clone(),
            hashin: self.hashin.clone(),
        }
        .into())
    }
}

/// The value a `mem_result` cell keeps: the caller-filtered result with its
/// artifacts **unguarded**, plus how to guard them. [`claim`](Self::claim)
/// hands each caller an [`EResult`] whose artifacts carry a strong read — so
/// the cell itself never keeps the revision locked. See [`GuardSlot`].
pub(crate) struct MemoResult {
    eresult: Arc<EResult>,
    slot: Option<Arc<GuardSlot>>,
}

impl MemoResult {
    /// This caller's copy of the result. `handed` is the read the computation
    /// ran under, when this caller created the cell (see [`Handoff`]).
    ///
    /// A result with no artifacts — a meta edge (`OutputMatcher::None`), which
    /// wants only the hashouts — has nothing for a read to protect, so it takes
    /// no lock at all and shares the memoized value as is. That is most edges
    /// of a build, so it must stay free.
    async fn claim(
        &self,
        engine: &Engine,
        rs: &Arc<RequestState>,
        handed: Option<Arc<ResultReadGuard>>,
    ) -> anyhow::Result<Arc<EResult>> {
        let slot = match &self.slot {
            Some(slot)
                if !self.eresult.artifacts.is_empty()
                    || !self.eresult.support_artifacts.is_empty() =>
            {
                slot
            }
            _ => return Ok(Arc::clone(&self.eresult)),
        };
        let read = match handed {
            Some(read) => read,
            None => slot.hold(engine, rs).await?,
        };
        Ok(Arc::new(guard_eresult(&self.eresult, &read)))
    }
}

/// Lazily-resolved home of a hit's blobs: `Some(rev)` if a remote can still serve
/// the revision, `None` if none can (no readable cache, the target opted out of
/// remote, or the revision is gone). Once it *answers* the answer is shared by
/// every caller of the addr; an init that errors (cancelled, transport failure)
/// leaves the cell unset so the next caller retries rather than inheriting one
/// caller's bad luck. See [`LockedResolution::remote`].
type RemoteCell = tokio::sync::OnceCell<Option<Arc<RemoteRevision>>>;

/// A [`RemoteCell`] whose answer is already known — the executed / force / shell
/// paths (no manifest, so nothing to pull) and the freshly-mirrored remote hit.
fn known_remote(rev: Option<Arc<RemoteRevision>>) -> RemoteCell {
    RemoteCell::new_with(Some(rev))
}

/// Check that rebuilding a revision whose bytes turned out to be unavailable
/// reproduced the `hashout`s its manifest promised.
///
/// Presence is decided at the manifest level, so by the time a read discovers the
/// bytes are gone the revision has already been published as a hit: a dependent
/// may have folded these `hashout`s into its own `hashin` and cached artifacts
/// under it. If the rebuild yields different ones, that dependent's cache key
/// describes a version of this target that no longer exists anywhere — a silent
/// wrong build that outlives the run, in the shared cache. Failing the run is the
/// only honest outcome; the cause is a non-reproducible target, not a cache bug,
/// and the message says so.
///
/// Compared as sorted multisets: manifest order is not part of the contract, and
/// a dependent's key folds the hashouts sorted anyway (`Engine::inner_meta` sorts
/// before hashing), so a pure re-ordering changes nothing downstream.
///
/// The compared element is `(type, group, hashout)`, not the bare hashout. The
/// bare-hashout multiset would pass a rebuild that merely *permuted* which group
/// holds which bytes — and a dependent asking `Exact(["a"])` would then get
/// different bytes under an unchanged `hashin`, because the group→hashout mapping
/// is itself absent from the cache key. That gap is pre-existing and wider than
/// this branch, but the guard is here, so it checks the stronger property.
///
/// **In-process only.** It reconciles this process's rebuild against the manifest
/// this process read. Another process holding its own riding read of the same
/// revision is not covered — see the exemption written up at the call site.
fn reconcile_rebuilt_hashouts(
    addr: &Addr,
    hashin: &str,
    manifest: &Manifest,
    produced: &[ResultArtifact],
) -> anyhow::Result<()> {
    // A log is surfaced by no read path, so neither side compares it.
    let mut promised: Vec<(&ManifestArtifactType, &str, &str)> = manifest
        .artifacts
        .iter()
        .filter(|a| a.r#type.reaches_dependents())
        .map(|a| (&a.r#type, a.group.as_str(), a.hashout.as_str()))
        .collect();
    // Owned first: `hashout()` yields a `String` per artifact, which the borrowed
    // comparison tuples below then point into.
    let rebuilt_owned: Vec<(&ManifestArtifactType, &str, String)> = produced
        .iter()
        .filter(|a| a.r#type.reaches_dependents())
        .map(|a| {
            let group = a.group.as_str();
            let hashout = a
                .content
                .hashout()
                .with_context(|| format!("reading rebuilt hashout of {addr} group {group:?}"))?;
            anyhow::Ok((&a.r#type, group, hashout))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut rebuilt: Vec<(&ManifestArtifactType, &str, &str)> = rebuilt_owned
        .iter()
        .map(|(t, g, h)| (*t, *g, h.as_str()))
        .collect();
    promised.sort_unstable();
    rebuilt.sort_unstable();
    if promised == rebuilt {
        return Ok(());
    }
    // The first line is what a one-line renderer (the TUI) shows, cut from the
    // right after the addr it already prints — and the target-failure context
    // names the addr again — so it leads with the action and repeats no addr.
    // The rest is the account.
    anyhow::bail!(
        "re-run to continue: the rebuild differs from cached revision {hashin}\n\
         The revision was used as a cache hit, then its blobs turned out to be unavailable \
         (reclaimed by a local GC or an object-store lifecycle rule, or a failed transfer), and \
         rebuilding it produced different outputs:\n  \
         cached:   {promised:?}\n  rebuilt:  {rebuilt:?}\n\
         This run stops because targets in it may already have keyed their cache entries on the \
         cached outputs, which no longer exist. The rebuilt outputs have replaced them in this \
         machine's cache, so re-running gets past this target.\n\
         To prevent this: the same inputs must always produce the same outputs. Something this \
         target writes depends on what it does not declare (an absolute path, a timestamp, host \
         state), or a heph or plugin upgrade changed what it writes without changing its cache \
         key. It goes unnoticed until a cached blob is gone and the revision is rebuilt."
    )
}

/// Pull one blob of `rev` into the local cache. A free function taking every
/// capture by value so the memoizer cell it feeds
/// ([`RequestStateData::mem_remote_blob`](crate::engine::request_state::RequestStateData))
/// gets a plain `'static` future.
async fn pull_one_remote_blob(
    engine: Arc<Engine>,
    rs: Arc<RequestState>,
    rev: Arc<RemoteRevision>,
    addr: Addr,
    hashin: String,
    name: String,
) -> anyhow::Result<bool> {
    let ctoken = rs.ctoken().clone_arc();
    engine
        .pull_remote_blobs(ctoken.as_ref(), &addr, &hashin, &rev, &[name])
        .await
}

/// The full freshly-produced artifact set of an executing [`LockedResolution`]
/// cell (every output group), shared across all `(outputs, is_top)` callers and
/// filtered per caller by [`build_eresult`].
#[derive(Clone)]
pub(crate) struct ExecutedArtifacts {
    cached: Vec<ResultArtifact>,
    /// Every Output and SupportFile of the run, built once for the revision.
    meta: Arc<[ArtifactMeta]>,
    /// The run wrote some of its output to the user's terminal (D6.1). A
    /// failure after the memoized execute, the codegen write-back, records it
    /// from here, as the cache store records it inside. Reaches no hash (E9).
    streamed: bool,
}

/// The refusal for `--shell=ADDR` asked for when the client has no terminal.
///
/// The addressed form's terminal rides on the request rather than on `opts`
/// (see `ShellTarget`), so both entry points check it alongside the bare form —
/// and it must be a refusal, not a silent plain build, or `--shell=ADDR` would
/// be discarded exactly the way this feature exists to stop.
fn shell_target_without_terminal(rs: &RequestState) -> Option<ShellNeedsSingleTarget> {
    rs.shell_target()
        .filter(|target| target.terminal.is_none())
        .map(|target| ShellNeedsSingleTarget::NotInteractive {
            addr: target.addr.clone(),
        })
}

/// Whether this frame actually receives the terminal. The one rule: the
/// terminal chokepoint in `inner_result_addr` hands out `ExecuteOptions` from
/// it.
///
/// `opts.interactive` alone answers the wrong question once `--shell=ADDR` is
/// in play: the terminal is then the request's, and only the named addr gets
/// it. It decides who *gets* the terminal, never whether output reached it:
/// that is the wrapper's [`TerminalUse`], recorded from the bytes it wrote.
fn frame_gets_terminal(rs: &RequestState, addr: &Addr, opts: &ResultOptions) -> bool {
    match rs.shell_target() {
        Some(target) => target.addr == *addr,
        None => opts.interactive.is_some(),
    }
}

/// Single classifier chokepoint for any target error.
///
/// Decides whether an error is this target's **own** failure (record it once in
/// the per-request registry, return a fresh `UpstreamFailed{root: addr}`) or
/// merely collateral from a failing dependency (propagate a fresh
/// `UpstreamFailed{root}` without recording). Cancellation is propagated as-is.
///
/// Every collateral hop replaces (never wraps) its incoming error with a fresh
/// `UpstreamFailed`, so chain depth stays O(1) on any graph.
fn classify_failure(rs: &RequestState, addr: &Addr, e: anyhow::Error) -> anyhow::Error {
    classify_failure_fresh(rs, addr, e).0
}

/// [`classify_failure`], also saying whether this call recorded the failure:
/// false for collateral, a propagated error, or an own failure another
/// caller recorded first.
fn classify_failure_fresh(
    rs: &RequestState,
    addr: &Addr,
    e: anyhow::Error,
) -> (anyhow::Error, bool) {
    let (culprit, entry) = match failure_fate(addr, &e) {
        FailureFate::Propagate => return (e, false),
        FailureFate::Cancelled => return (anyhow::Error::new(CancelledError), false),
        FailureFate::Upstream(root) => return (UpstreamFailed { root }.into(), false),
        FailureFate::Shell(shell) => return (anyhow::Error::new(shell.clone()), false),
        FailureFate::Each {
            members, culprit, ..
        } => return classify_each(rs, addr, members, culprit),
        FailureFate::Blame { culprit, entry } => (culprit, entry.clone()),
    };
    let e = match culprit {
        Culprit::File(_) => first_member(e),
        Culprit::Target(_) => without_stops(e),
    };
    record_culprit(rs, addr, e, culprit, entry)
}

/// A keep-going fan-out's aggregate with each member shared, as an
/// expansion's are (D1.f): the classifier can then hand a member on owned,
/// recording each against its own culprit, or a broken file's diagnostic
/// once ([`first_member`]). Anything but a bare aggregate (a sole error,
/// whatever it wraps) is unchanged.
fn shared_members(e: anyhow::Error) -> anyhow::Error {
    // A context over an aggregate is a chain of two: downcasting it by value
    // would drop the context.
    if e.chain().nth(1).is_some() {
        return e;
    }
    match e.downcast::<MultiError>() {
        Ok(multi) => MultiError(
            multi
                .0
                .into_iter()
                .map(|m| {
                    if hcore::hmemoizer::is_shared(&m) {
                        m
                    } else {
                        hcore::hmemoizer::nest(m)
                    }
                })
                .collect(),
        )
        .into(),
        Err(e) => e,
    }
}

/// A file culprit's error as one member: when `e` aggregates several, every
/// one blames the file (else [`failure_fate`] would not have), each through
/// its own entry, and each says the same evaluation error. Recording them all
/// printed the file's diagnostic once per entry; the first one says it once,
/// as the record's entry is the first member's. `e` itself when it holds no
/// aggregate, or when no member can be had owned.
fn first_member(e: anyhow::Error) -> anyhow::Error {
    let Some(multi) = downcast_chain_ref::<MultiError>(&e) else {
        return e;
    };
    if let Some(first) = unrecorded(multi).next().and_then(hcore::hmemoizer::share) {
        return first;
    }
    match e.downcast::<MultiError>() {
        Ok(multi) => {
            let mut members = multi.0;
            match members.iter().position(|m| {
                downcast_chain_ref::<UpstreamFailed>(m).is_none()
                    && !hplugin::error::is_cancelled(m)
            }) {
                Some(i) => members.swap_remove(i),
                None => MultiError(members).into(),
            }
        }
        Err(e) => e,
    }
}

/// Where in `culprit`'s declaring call its failure `e` points, for a record
/// that has no location of its own: the option the error is about (a field
/// the driver's spec parse refused, an unknown option, the `driver` no plugin
/// registered), else the call itself for a failure to parse the spec. `None`
/// for any other failure: a run, a link or a cache failure is not about the
/// declaration, even when its chain happens to name an option. Credential
/// failures carry the option they are about, typed, at any stage: a
/// credential's `present` naming what it does not have, the `sources` of the
/// credential closing a credential loop, and a target listed under
/// `credentials` that is none.
fn culprit_location(
    rs: &RequestState,
    culprit: &Addr,
    e: &anyhow::Error,
    stage: hcore::diagnostic::Stage,
) -> Option<hplugin::provider::DeclAt> {
    // A credential's `present` naming what it does not have: located where
    // the presentation failed, at that credential's `present`.
    if let Some(d) = hcore::hmemoizer::find::<crate::engine::credential::PresentDefect>(e)
        && &d.credential == culprit
    {
        return d.at.clone();
    }
    // A credential loop: at the closing credential's `sources`.
    if let Some(l) = hcore::hmemoizer::find::<crate::engine::credential::CredentialLoop>(e)
        && &l.closing == culprit
    {
        return l.at.clone();
    }
    // A credential listed under `deps`/`tools`: at that option.
    if let Some(c) = hcore::hmemoizer::find::<crate::engine::credential::CredentialAsInput>(e)
        && &c.consumer == culprit
    {
        return c.at.clone();
    }
    // An input selecting a group its dep does not declare: at that option.
    if let Some(u) = hcore::hmemoizer::find::<crate::engine::expand::UndeclaredOutputGroup>(e)
        && &u.consumer == culprit
    {
        return u.at.clone();
    }
    // A runner named with a `|group`: at its `runner` option.
    if let Some(r) = hcore::hmemoizer::find::<crate::engine::expand::RunnerGroupSelection>(e)
        && r.consumer.as_ref() == Some(culprit)
    {
        return r.at.clone();
    }
    let no_driver = downcast_chain_ref::<hplugin::error::DriverNotFound>(e).is_some();
    if stage != hcore::diagnostic::Stage::Parse && !no_driver {
        return None;
    }
    // A target listed under `credentials` that is none: at that option.
    if let Some(n) = downcast_chain_ref::<crate::engine::credential::NotACredential>(e)
        && &n.consumer == culprit
    {
        return n.at.clone();
    }
    let field = hplugin::htspec::error_option(e)
        .or_else(|| no_driver.then_some(hplugin::error::DriverNotFound::FIELD));
    // `get_def` loaded the index before raising either failure.
    rs.loaded_decl_field_loc(culprit, field)
}

/// The diagnostic for a spec parse that refused an option `driver` does not
/// know (D4): "unknown option `dep` for driver `bash`", the nearest options
/// and the valid ones as hints. Inside a nested option it names that option
/// too (`` in `cache` ``). `None` when `e` is not about an unknown option, or
/// came from a cdylib driver, whose error is text only (its text carries the
/// same suggestion).
fn unknown_option_diagnostic(
    e: &anyhow::Error,
    driver: &str,
) -> Option<hplugin::diagnostic::Diagnostic> {
    let unknown = downcast_chain_ref::<hplugin::htspec::UnknownOptions>(e)?;
    let within = downcast_chain_ref::<hplugin::htspec::OptionContext>(e)
        .map(|c| format!(" in `{}`", c.key))
        .unwrap_or_default();
    let message = format!(
        "{}{within} for driver `{}`",
        unknown.message(),
        hcore::diagnostic::escape_control(driver)
    );
    let mut d = hplugin::diagnostic::Diagnostic::new(hcore::diagnostic::Stage::Parse, message);
    d.hints = unknown.hints();
    // The diagnostic restates the chain under it, so no frame of it reaches
    // the record as a cause: the driver's own
    // words around the refusal (where such an option does belong) are kept
    // as hints, after the suggestions.
    d.hints.extend(
        hcore::hmemoizer::frames(e)
            .into_iter()
            .filter(|f| {
                !hplugin::diagnostic::is_internal_frame(f)
                    && f.downcast_ref::<hplugin::htspec::UnknownOptions>()
                        .is_none()
                    && f.downcast_ref::<hplugin::htspec::OptionContext>().is_none()
            })
            .map(|f| f.error().to_string())
            .filter(|text| !text.is_empty())
            .map(|text| {
                hcore::diagnostic::Hint::new(
                    hcore::diagnostic::HintKind::Other,
                    hcore::diagnostic::escape_control(&text),
                )
            }),
    );
    d.restates_source = true;
    Some(d)
}

/// Lists the package of each not-found in `e` whose record the classifier is
/// about to make, so [`not_found::suggest`](crate::engine::not_found::suggest)
/// finds the names (D4). Only for a target culprit nobody has claimed yet: a
/// not-found that is control flow (a `skip_unresolvable` candidate), a
/// collateral marker or a record already made lists nothing. Error path
/// only, and every caller awaits it right before it classifies `e`.
async fn prime_not_found(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
    e: &anyhow::Error,
) {
    fn unclaimed_not_found<'e>(
        rs: &RequestState,
        culprit: &Culprit,
        e: &'e anyhow::Error,
    ) -> Option<&'e hmodel::htpkg::PkgBuf> {
        let Culprit::Target(_) = culprit else {
            return None;
        };
        let nf = downcast_chain_ref::<TargetNotFoundError>(e)?;
        rs.get_culprit_failure(culprit)
            .is_none()
            .then_some(&nf.addr.package)
    }
    let mut pkgs: Vec<&hmodel::htpkg::PkgBuf> = Vec::new();
    match failure_fate(addr, e) {
        FailureFate::Blame { culprit, .. } => pkgs.extend(unclaimed_not_found(rs, &culprit, e)),
        FailureFate::Each { members, .. } => {
            for inner in unrecorded(members) {
                pkgs.extend(unclaimed_not_found(rs, &blame(addr, inner).0, inner));
            }
        }
        _ => {}
    }
    pkgs.dedup();
    for pkg in pkgs {
        // Boxed: every result future would otherwise hold the listing's.
        Box::pin(engine.load_not_found(rs, pkg)).await;
    }
}

/// `fut`, a scope's work, with [`prime_not_found`] on its error: inside the
/// scope, before the scope's `on_error` classifies it.
async fn primed<T>(
    fut: impl Future<Output = anyhow::Result<T>>,
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
) -> anyhow::Result<T> {
    let out = fut.await;
    if let Err(e) = &out {
        prime_not_found(engine, rs, addr, e).await;
    }
    out
}

/// `e`'s record against `culprit`, entered through `entry` and reached by
/// `path`, met at `addr`: compacted, with its suggestions and its
/// declaration's location, as every box and `--json` read it.
fn culprit_record(
    rs: &RequestState,
    addr: &Addr,
    e: &anyhow::Error,
    culprit: &Culprit,
    entry: &Addr,
    path: &[Addr],
) -> hcore::failure::FailureRecord {
    let scrub = match culprit.target() {
        Some(c) => rs.scrub_for(&[addr, entry, c]),
        None => rs.scrub_for(&[addr, entry]),
    };
    let mut record = crate::engine::failure_record::compact(e, culprit, entry, &scrub);
    if let Culprit::Target(c) = culprit {
        record = crate::engine::not_found::suggest(rs, record, c, e, &scrub);
    }
    // An address `heph run` requested itself, refused for its params (a
    // family left unbound, an undeclared arg), is told to bind with
    // `--param`; a dependency keeps the address form its dependent can
    // write. Requested itself: its path from a requested target is itself
    // alone (`culprit_path`); `entry` is where the failure was met, which
    // for a dependency on a family is the family too.
    if rs.run_param() && culprit.target() == Some(entry) && path == std::slice::from_ref(entry) {
        use crate::engine::params::{ParamError, refusal};
        use hplugin::error::{BindForm, FamilyUnbound};
        if let Some(f) = refusal::<FamilyUnbound>(e)
            && f.addr == *entry
        {
            record.diagnostic.hints = f.hints(BindForm::RunParam);
        } else if let Some(p) = refusal::<ParamError>(e)
            && p.addr() == entry
        {
            record.diagnostic.hints = p.hints(BindForm::RunParam);
        }
    }
    record.path = path.iter().map(Addr::format).collect();
    if record.diagnostic.location.is_none()
        && let Culprit::Target(c) = culprit
        && let Some(at) = culprit_location(rs, c, e, record.diagnostic.stage)
    {
        // A location the text may no longer be at says so, in the
        // message both renderers show, within the caps `compact` kept.
        crate::engine::failure_record::locate(&mut record, at);
    }
    record
}

/// The record `heph run` draws its box from, for `e`, a failure a walk met
/// at `addr` outside [`Engine::result`] (`heph validate`'s checks): blamed,
/// compacted, suggested, located and given its path from a target
/// [`RequestState::mark_requested`] named, as a recorded failure is. It is
/// recorded nowhere: no registry claim, no failure slot, no event.
pub async fn failure_record_of(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
    e: &anyhow::Error,
) -> hcore::failure::FailureRecord {
    prime_not_found(engine, rs, addr, e).await;
    let (culprit, entry) = blame(addr, e);
    let path = rs.culprit_path(&entry);
    culprit_record(rs, addr, e, &culprit, &entry, &path)
}

/// [`failure_record_of`] for a failure a walk met at no target: scanning a
/// package (`heph validate`'s complete walk, EVAL-11). Blamed only on the
/// culprit its chain names, as a keep-going walk's skip of no target is
/// ([`gap_record`]), and given no path: no target led into it. `None` when
/// the chain names no culprit. Recorded nowhere.
pub fn walk_failure_record(
    rs: &RequestState,
    e: &anyhow::Error,
) -> Option<hcore::failure::FailureRecord> {
    culprit_on_chain(e)?;
    Some(gap_record(rs, None, e).0)
}

/// The record a keep-going walk keeps for `e`, which skipped the target
/// `at`, or a package or a provider's listing (`None`), with whether the
/// failure is the skipped scope's own (S1): what the incomplete-selection
/// block draws for an example, with the box's own rows. Blamed as a box's
/// record is ([`blame`]); a skip of no target is blamed only on what its
/// chain names ([`culprit_on_chain`]), and with nothing named the record
/// is the error alone, the scope's own. Recorded nowhere, and given no path:
/// the block's first column says what was reached.
pub(crate) fn gap_record(
    rs: &RequestState,
    at: Option<&Addr>,
    e: &anyhow::Error,
) -> (hcore::failure::FailureRecord, bool) {
    if let Some(addr) = at {
        let (culprit, entry) = blame(addr, e);
        let own = culprit.target() == Some(addr);
        return (culprit_record(rs, addr, e, &culprit, &entry, &[]), own);
    }
    let (culprit, entry) = named_culprit(e);
    match (&culprit, entry) {
        (Some(c), Some(entry)) => (culprit_record(rs, entry, e, c, entry, &[]), false),
        _ => {
            let scrub = rs.scrub_for(&[]);
            let record =
                crate::engine::failure_record::compact_as(e, culprit.as_ref(), None, &scrub);
            (record, culprit.is_none())
        }
    }
}

/// Records `e` against `culprit`, entered through `entry`, and returns the
/// marker naming it, with whether this call's record won the claim.
fn record_culprit(
    rs: &RequestState,
    addr: &Addr,
    e: anyhow::Error,
    culprit: Culprit,
    entry: Addr,
) -> (anyhow::Error, bool) {
    record_culprit_ref(rs, addr, &e, culprit, entry)
}

/// [`record_culprit`] for a failure borrowed out of a larger error (one
/// member of an aggregate: [`the_cycle`]).
fn record_culprit_ref(
    rs: &RequestState,
    addr: &Addr,
    e: &anyhow::Error,
    culprit: Culprit,
    entry: Addr,
) -> (anyhow::Error, bool) {
    // A culprit's failure — this target's own, an input whose def failed, a
    // declarer naming a missing dep, a source file that did not evaluate:
    // record the rich diagnostic once against the culprit (first-writer-wins)
    // and propagate a cheap marker naming it. This target, when it is not the
    // culprit, is skipped.
    // The log and its tail are always kept (D6.1): whether the output already
    // streamed to the user's terminal is recorded beside them, from what the
    // wrapper wrote, and each renderer decides what to show.
    // The path alone: an in-memory tail (credential material) reaches
    // renderers scrubbed, through the record's `LogRef` (E2).
    let log = failure_slot_log(e).map(|l| l.without_memory());
    let outputs = failure_slot_out(e);
    let slot = downcast_chain_ref::<crate::engine::failure_slot::FailureSlot>(e);
    let fixes = slot.and_then(|s| s.fixes.clone());
    let sandbox = slot.and_then(|s| s.sandbox.clone());
    // The run's slot the claim's diagnostic joins, and whether it is
    // credential material's, which gets none (a lead decision: see
    // `write_claim_for`).
    let slot_fill = slot.and_then(|s| s.fill_id.clone());
    let material = slot.is_some_and(|s| s.material);
    // The run wrote nothing (RUN-19): its slot says so, or the failure
    // another request recorded and this one surfaces.
    let wrote_nothing = match slot {
        Some(s) => s.wrote_nothing,
        None => downcast_chain_ref::<TargetFailure>(e).is_some_and(|f| f.wrote_nothing),
    };
    let streamed = crate::engine::failure_slot::RunStreamed::on(e);
    // Walked before the claim, never under the failures lock (`dep_dag`
    // stays a leaf). Skipped when another caller already holds the claim:
    // this record would be dropped.
    let unclaimed = rs.get_culprit_failure(&culprit).is_none();
    let path = if unclaimed {
        rs.culprit_path(&entry)
    } else {
        Vec::new()
    };
    // A culprit that is not this target has no scope of its own to announce
    // it (an input whose def failed, a declarer reached through a group or a
    // transitive dep, a source file): the claim's winner announces it, so
    // every live view sees the failure once. This target's own failure is
    // announced by its caller (its scope's end, or `fail_unscoped`).
    let announce = (unclaimed && !matches!(&culprit, Culprit::Target(c) if c == addr)).then(|| {
        (
            crate::engine::event::ErrorDetail::for_event(e, &rs.data),
            path.clone(),
            entry.clone(),
        )
    });
    // Compacted once, here, for the claim's winner only: the one choke point
    // where a failure is scrubbed and bounded (D7b, I7).
    let record = unclaimed.then(|| Arc::new(culprit_record(rs, addr, e, &culprit, &entry, &path)));
    let claim = record
        .as_ref()
        .filter(|r| !r.surface_top && !material)
        .map(|r| crate::engine::failure_slot::ClaimWrite {
            culprit: culprit.clone(),
            record: Arc::clone(r),
            fill_id: slot_fill,
            // The package of the target that led into the file (the path
            // ends there too, so it names no other).
            packages: match &culprit {
                Culprit::File(_) => vec![entry.package.as_str().to_owned()],
                Culprit::Target(_) => Vec::new(),
            },
            // The provider whose `get` evaluated the file (H-M3).
            provider: match &culprit {
                Culprit::File(_) => {
                    hcore::hmemoizer::innermost::<crate::engine::discovery::InProvider>(e)
                        .map(|p| p.provider.clone())
                }
                Culprit::Target(_) => None,
            },
        });
    let mut failure = TargetFailure::new(entry);
    if let Some(record) = record {
        failure = failure.with_record(record);
    }
    let fresh = rs.record_failure(
        culprit.clone(),
        Arc::new(
            failure
                .with_path(path)
                .with_file(match &culprit {
                    Culprit::File(file) => Some(Arc::clone(file)),
                    Culprit::Target(_) => None,
                })
                .with_log(log)
                .with_outputs(outputs)
                .with_fixes(fixes)
                .with_sandbox(sandbox)
                .with_streamed(streamed)
                .with_wrote_nothing(wrote_nothing)
                .with_revision_changed(revision_changed(e))
                .with_refusal(crate::engine::params::kept_refusal(e)),
        ),
    );
    if fresh && let Some(claim) = claim {
        write_claim_for(rs, claim);
    }
    if fresh && let Some((detail, path, entry)) = announce {
        announce_culprit(rs, &culprit, &entry, detail, &path);
    }
    (UpstreamFailed { root: culprit }.into(), fresh)
}

/// Whether to ask if `heph log` can read the recorded culprit `addr`'s log,
/// for its `log:` row: not when its run wrote nothing (RUN-19), whose record
/// then has no log and no `log_readable`, so no row points at a log with
/// nothing in it. `heph log` may still find that run's empty log; the
/// question is not asked, rather than answered "no" (`none kept`).
fn asks_log_readable(rs: &RequestState, addr: &Addr) -> bool {
    !rs.get_failure(addr).is_some_and(|f| f.wrote_nothing)
}

/// The revision that changed under the request, when `e` is that failure:
/// on its chain, or on a failure another request recorded and surfaced.
fn revision_changed(e: &anyhow::Error) -> Option<RevisionChangedError> {
    downcast_chain_ref::<RevisionChangedError>(e)
        .cloned()
        .or_else(|| {
            downcast_chain_ref::<TargetFailure>(e).and_then(|tf| tf.revision_changed.clone())
        })
}

/// A fresh claim's record into its culprit's failure slot, in the
/// background, counted on `bg_pending` ([`failure_slot::write_claim`]).
///
/// Not for credential material: a run whose outputs are material keeps no
/// log on disk, and its record keeps none either (a lead decision). A
/// material target that fails before it runs has no slot on the chain to
/// say so and still gets a slot holding only `diagnostic.json`, already
/// scrubbed. Not for a record another request surfaced (`surface_top`):
/// that request wrote it.
///
/// [`failure_slot::write_claim`]: crate::engine::failure_slot::write_claim
fn write_claim_for(rs: &RequestState, claim: crate::engine::failure_slot::ClaimWrite) {
    let Some(engine) = rs.data.engine.upgrade() else {
        return;
    };
    crate::engine::failure_slot::write_claim(engine, rs.bg_pending(), claim);
}

/// [`FailureFate::Each`]: each culprit's members recorded against it, and a
/// marker naming the lead `culprit` returned. Fresh when the lead's record
/// was this call's.
///
/// A culprit with one member goes back through the chokepoint, which sees a
/// strictly smaller error (a member, never this aggregate). One with several
/// is recorded directly against the culprit, through its first member's
/// entry, as an aggregate: classifying that aggregate again would ask
/// [`failure_fate`] the question this call is answering.
fn classify_each(
    rs: &RequestState,
    addr: &Addr,
    members: &MultiError,
    lead: Culprit,
) -> (anyhow::Error, bool) {
    let mut by_culprit: Vec<(Culprit, Addr, Vec<anyhow::Error>)> = Vec::new();
    for inner in unrecorded(members) {
        let Some(owned) = hcore::hmemoizer::share(inner) else {
            continue;
        };
        let (culprit, entry) = blame(addr, inner);
        match by_culprit.iter_mut().find(|(c, _, _)| *c == culprit) {
            Some((_, _, errs)) => errs.push(owned),
            None => by_culprit.push((culprit, entry, vec![owned])),
        }
    }
    let mut fresh = false;
    for (culprit, entry, mut errs) in by_culprit {
        let recorded = match errs.pop() {
            Some(sole) if errs.is_empty() => classify_failure_fresh(rs, addr, sole).1,
            // A file says its evaluation error once, through its first
            // member's entry (see `first_member`).
            Some(last) if matches!(culprit, Culprit::File(_)) => {
                let first = errs.into_iter().next().unwrap_or(last);
                record_culprit(rs, addr, first, culprit.clone(), entry).1
            }
            last => {
                errs.extend(last);
                record_culprit(rs, addr, MultiError(errs).into(), culprit.clone(), entry).1
            }
        };
        if culprit == lead {
            fresh = recorded;
        }
    }
    (UpstreamFailed { root: lead }.into(), fresh)
}

/// The event that announces a culprit with no scope of its own, sent once by
/// the claim's winner: a `FileFailed` for a source file that did not evaluate
/// (a path never goes in an address field), else a synthetic
/// `ResultStart`/`ResultEnd` pair for the culprit target, or only the
/// `ResultEnd` when the target's own scope already opened.
fn announce_culprit(
    rs: &RequestState,
    culprit: &Culprit,
    entry: &Addr,
    detail: crate::engine::event::ErrorDetail,
    path: &[Addr],
) {
    use crate::engine::event::BuildEventKind;
    let path = path.iter().map(Addr::format).collect();
    // Announced by the claim's winner, after the claim: the record is there.
    let record = rs
        .get_culprit_failure(culprit)
        .map(|f| Arc::clone(&f.record));
    match culprit {
        Culprit::File(file) => rs.emit(BuildEventKind::FileFailed {
            file: file.to_string(),
            entry: entry.clone(),
            error: record
                .as_deref()
                .and_then(record_message)
                .unwrap_or(detail.message),
            path,
            failure: record.map(|r| Box::new((*r).clone())),
        }),
        Culprit::Target(addr) => {
            // A culprit whose own scope already opened (its locked
            // resolution is done: a target blamed for the `transitive` its
            // consumer merged, after it built) has its row: a second
            // `ResultStart` would reopen a row that already ended. Only
            // the End, which a consumer that missed the failure (the JSON
            // fold's culprit record) still needs.
            let opened = rs
                .data
                .mem_locked_result
                .peek(&AddrKey(addr.clone()))
                .is_some();
            if !opened {
                rs.emit(BuildEventKind::ResultStart {
                    addr: addr.format(),
                });
            }
            rs.emit(result_end_event(
                rs,
                addr,
                Some(detail),
                EndBlame::Culprit { path, record },
                None,
            ));
        }
    }
}

/// A selection's walk failing on a source file that did not evaluate (a
/// requested target's package probed during matcher resolution): recorded
/// against the file (U2), through the same registry as every other culprit,
/// so it is one failure however many requested targets the file holds, and
/// the run reports it like any other. The record's address is the requested
/// one that led into the file. Any other walk error, one from a matcher that
/// names no address (a package pattern), and one from a walk of a package no
/// named address is in, is returned unchanged.
fn blame_walk_failure(rs: &RequestState, matcher: &Matcher, e: anyhow::Error) -> anyhow::Error {
    let Some(file) = downcast_chain_ref::<FileEvalFailed>(&e) else {
        return e;
    };
    if hplugin::error::is_cancelled(&e) {
        return e;
    }
    // The package the walk was scanning: the broken file may be any file
    // the provider read for it (e.g. one a BUILD file loads), anywhere in
    // the tree. The
    // file's own directory only when the walk did not say (a confirm's
    // resolution, which names its target's package anyway).
    // A scanned package no named address is in was walked for a package
    // pattern: none of them led into the file.
    let (pkg, any) = match downcast_chain_ref::<crate::engine::discovery::WalkedPackage>(&e) {
        Some(w) => (w.package.as_str(), false),
        None => (
            std::path::Path::new(&*file.file)
                .parent()
                .and_then(std::path::Path::to_str)
                .unwrap_or(""),
            true,
        ),
    };
    let Some(entry) = walk_entry(matcher, pkg, any) else {
        return e;
    };
    // Named by the selection, so requested though its match never resolved:
    // the record's path is `[entry]`.
    rs.mark_requested(&entry);
    classify_failure_fresh(rs, &entry, e).0
}

/// The matcher's first named address in package `pkg`, else (when `any`)
/// its first named address: what a failed walk of `pkg` was resolving for.
fn walk_entry(matcher: &Matcher, pkg: &str, any: bool) -> Option<Addr> {
    fn named<'m>(m: &'m Matcher, out: &mut Vec<&'m Addr>) {
        match m {
            Matcher::Addr(a) => out.push(a),
            Matcher::Or(ms) | Matcher::And(ms) => ms.iter().for_each(|m| named(m, out)),
            Matcher::Not(_)
            | Matcher::Label(_)
            | Matcher::Driver(_)
            | Matcher::Package(_)
            | Matcher::PackagePrefix(_)
            | Matcher::TreeOutputTo(_) => {}
        }
    }
    let mut addrs = Vec::new();
    named(matcher, &mut addrs);
    addrs
        .iter()
        .find(|a| a.package.as_str() == pkg)
        .or_else(|| addrs.first().filter(|_| any))
        .map(|a| (*a).clone())
}

/// The address a collateral end names as `upstream_of` for `root`: the
/// culprit target, or for a file the address that led into it (read from
/// its record). A path never goes in an address field.
fn upstream_addr(rs: &RequestState, root: &Culprit) -> Option<String> {
    match root {
        Culprit::Target(addr) => Some(addr.format()),
        Culprit::File(_) => rs.get_culprit_failure(root).map(|f| f.addr.format()),
    }
}

/// The `error` an event carries for a culprit whose record rides it: the
/// record's message, compacted and scrubbed (I7). `None` when it is empty.
fn record_message(r: &hcore::failure::FailureRecord) -> Option<String> {
    let m = &r.diagnostic.message;
    (!m.trim().is_empty()).then(|| m.clone())
}

/// `addr`'s `ResultEnd`, for its result scope and for a failure
/// [`Engine::fail_unscoped`] reports outside one: one builder, so the two
/// cannot disagree on what a consumer learns. `upstream_of` is
/// [`failure_fate`]'s root, never read off the error: the chain hides a
/// marker behind the memoizer's shared wrapper (a `meta:` context over a
/// dependency's failure) or inside an aggregation, and an end that missed it
/// called collateral damage a root failure.
fn result_end_event(
    rs: &RequestState,
    addr: &Addr,
    error: Option<crate::engine::event::ErrorDetail>,
    blame: EndBlame,
    log_readable: Option<bool>,
) -> crate::engine::event::BuildEventKind {
    match error {
        Some(mut d) => {
            d.upstream_of = None;
            let duplicate = matches!(blame, EndBlame::Duplicate { .. });
            let (upstream_file, path, record) = match blame {
                EndBlame::Unknown => (None, Vec::new(), None),
                EndBlame::Duplicate { file } => (file, Vec::new(), None),
                EndBlame::Skipped { of, file } => {
                    d.upstream_of = Some(of);
                    (file, Vec::new(), None)
                }
                EndBlame::Culprit { path, record } => (None, path, record),
            };
            let addr_str = addr.format();
            let cancelled = rs.end_is_cancelled(&addr_str, &d);
            // The record is the culprit's box: a stop is no failure to box.
            // It answers whether the log is readable as the end does, as
            // `take_failures_with_logs_where` makes the exit's record answer:
            // the box reads only the record (`log: none kept`).
            let failure = record.filter(|_| !cancelled).map(|r| {
                let mut r = (*r).clone();
                if log_readable.is_some() {
                    r.left_behind.get_or_insert_default().log_readable = log_readable;
                }
                Box::new(r)
            });
            // A culprit's `error` is its record's message, the one its box
            // leads with, compacted and scrubbed once (I7); any other end's
            // was scrubbed when its detail was built (`for_event`).
            let message = match failure.as_deref().map(record_message) {
                Some(Some(m)) => m,
                _ => d.message,
            };
            // The final report's `took down:` row reads the same
            // `upstream_of` the event carries.
            if let Some(root) = &d.upstream_of
                && !cancelled
            {
                rs.record_took_down(root, &addr_str);
            }
            crate::engine::event::BuildEventKind::ResultEnd {
                addr: addr.clone(),
                error: Some(message),
                upstream_of: d.upstream_of,
                upstream_file,
                path,
                exit_status: d.exit_status,
                exit_code: d.exit_code,
                // Never the text (P13): the record names the log
                // (`failure.log`), and a reader streams it from the slot.
                // Kept on the wire, `None`, for an older reader.
                log_tail: None,
                timed_out: d.timed_out,
                cancelled,
                duplicate: duplicate && !cancelled,
                left_behind: left_behind(d.left_behind, log_readable),
                failure,
            }
        }
        None => crate::engine::event::BuildEventKind::ResultEnd {
            cancelled: false,
            duplicate: false,
            addr: addr.clone(),
            error: None,
            upstream_of: None,
            upstream_file: None,
            path: Vec::new(),
            exit_status: None,
            exit_code: None,
            log_tail: None,
            timed_out: None,
            left_behind: None,
            failure: None,
        },
    }
}

/// What a failed `ResultEnd` says about blame, decided by [`failure_fate`]
/// when the scope fails (D1.e): a skipped end names its root and never a
/// path; a culprit's own end carries its path from a requested target.
#[derive(Debug, Default)]
enum EndBlame {
    /// Neither (a stop, a cycle, a request-shape error, or a success).
    #[default]
    Unknown,
    /// Skipped because `of` failed: the culprit target, or the address that
    /// led into `file`, a source file that did not evaluate.
    Skipped { of: String, file: Option<String> },
    /// This end is the culprit's: the shortest path from a requested target,
    /// inclusive, and its record once the claim is decided
    /// ([`with_record`](Self::with_record)): what the end carries as
    /// `failure`.
    Culprit {
        path: Vec<String>,
        record: Option<Arc<hplugin::error::FailureRecord>>,
    },
    /// A culprit's own end that lost the claim (another end, a synthetic
    /// pair or a `FileFailed` announced the culprit first): it closes the
    /// row, flagged so no consumer boxes or counts it (D1.d). `file` is set
    /// when the culprit is a source file `addr` itself lives in: the end
    /// names it in `upstream_file`, so a consumer can tell the target was
    /// skipped because of its own file.
    Duplicate { file: Option<String> },
}

impl EndBlame {
    /// A culprit end with `addr`'s recorded failure attached, read once the
    /// claim is decided (after `classify_failure_fresh`): the record the
    /// end's `failure` carries. Every other end is returned unchanged.
    fn with_record(self, rs: &RequestState, addr: &Addr) -> Self {
        match self {
            Self::Culprit { path, record: None } => Self::Culprit {
                path,
                record: rs.get_failure(addr).map(|f| Arc::clone(&f.record)),
            },
            other => other,
        }
    }

    /// The end `fate` gives `addr`. Walks the request's `DepDag` for a
    /// culprit's path: never call it holding the failures lock.
    fn of(rs: &RequestState, addr: &Addr, fate: &FailureFate<'_>) -> Self {
        match fate {
            FailureFate::Upstream(root) => match upstream_addr(rs, root) {
                Some(of) => Self::Skipped {
                    of,
                    file: root.file().map(str::to_owned),
                },
                None => Self::Unknown,
            },
            FailureFate::Blame { culprit, entry } | FailureFate::Each { culprit, entry, .. }
                if entry != addr =>
            {
                Self::Skipped {
                    of: entry.format(),
                    file: culprit.file().map(str::to_owned),
                }
            }
            // A broken file reached through `addr` itself: the file's box is
            // its `FileFailed`, announced by the claim's winner.
            FailureFate::Blame {
                culprit: Culprit::File(file),
                ..
            }
            | FailureFate::Each {
                culprit: Culprit::File(file),
                ..
            } => Self::Duplicate {
                file: Some(file.to_string()),
            },
            FailureFate::Blame { .. } | FailureFate::Each { .. } => Self::Culprit {
                path: rs.culprit_path_strings(addr),
                record: None,
            },
            FailureFate::Propagate | FailureFate::Cancelled | FailureFate::Shell(_) => {
                Self::Unknown
            }
        }
    }
}

/// What [`classify_failure`] does with an error, decided on a borrow so the
/// end of a target's scope can ask too (whether to learn if its log can be
/// read) without taking the error.
enum FailureFate<'a> {
    /// Not a target's failure (a stop, a cycle, a request-shape error):
    /// propagated unchanged, never recorded.
    Propagate,
    /// An aggregate of nothing but stops: surfaced as a fresh
    /// `CancelledError`, so a Ctrl-C during deps never reads as a failure of
    /// this target.
    Cancelled,
    /// Collateral: a fresh marker naming the root, never recorded.
    Upstream(Culprit),
    /// A request-shape error aggregated with its identical siblings,
    /// surfaced alone.
    Shell(&'a ShellNeedsSingleTarget),
    /// A culprit's failure: recorded against `culprit`, with `entry` as the
    /// record's address (the culprit target, or for a file the address that
    /// led into it). This target's own when `culprit` is `Target(addr)`;
    /// otherwise this target is skipped.
    Blame { culprit: Culprit, entry: Addr },
    /// An expansion's failures (D1.f) blaming several culprits: each member
    /// is recorded against its own, those sharing one together. `culprit`
    /// and `entry` are the lead's, which this target's end reads as it
    /// would a `Blame`'s: this target's own when one member blames it, else
    /// the first member's.
    Each {
        members: &'a MultiError,
        culprit: Culprit,
        entry: Addr,
    },
}

impl FailureFate<'_> {
    /// Whether this target is itself the culprit.
    fn is_own(&self, addr: &Addr) -> bool {
        matches!(
            self,
            Self::Blame { culprit: Culprit::Target(c), .. }
                | Self::Each { culprit: Culprit::Target(c), .. } if c == addr
        )
    }
}

/// The members of an aggregate that are failures: neither a stop (a
/// sibling `--fail-fast` or the user stopped, never a culprit; U39) nor an
/// already-recorded marker.
fn unrecorded(multi: &MultiError) -> impl Iterator<Item = &anyhow::Error> {
    failed(multi).filter(|inner| downcast_chain_ref::<UpstreamFailed>(inner).is_none())
}

/// The members of an aggregate that are not a stop.
fn failed(multi: &MultiError) -> impl Iterator<Item = &anyhow::Error> {
    multi
        .0
        .iter()
        .filter(|inner| !hplugin::error::is_cancelled(inner))
}

/// `e` without the stops of the aggregate it is (U39): the one failure left
/// as itself, else an aggregate of those left. `e` unchanged when it is not
/// a bare aggregate (a context over one would be lost by value), or holds
/// no stop, or nothing else.
fn without_stops(e: anyhow::Error) -> anyhow::Error {
    let Some(multi) = e.downcast_ref::<MultiError>() else {
        return e;
    };
    let stops = multi
        .0
        .iter()
        .filter(|m| hplugin::error::is_cancelled(m))
        .count();
    if e.chain().nth(1).is_some() || stops == 0 || stops == multi.0.len() {
        return e;
    }
    match e.downcast::<MultiError>() {
        Ok(multi) => {
            let mut left: Vec<_> = multi
                .0
                .into_iter()
                .filter(|m| !hplugin::error::is_cancelled(m))
                .collect();
            match left.pop() {
                Some(sole) if left.is_empty() => sole,
                last => {
                    left.extend(last);
                    MultiError(left).into()
                }
            }
        }
        Err(e) => e,
    }
}

/// The culprit of a failure that is not a marker, a stop or a request
/// error (D1.c rules 4–6), and the address its record carries.
///
/// Walks every frame of the chain, outermost first, through the memoizer's
/// shared wrappers ([`hcore::hmemoizer::frames`]; an aggregate's members are
/// not entered), and keeps the innermost frame of each kind:
/// - a [`MissingDep`] blames its declarer;
/// - else the innermost [`InputDefFailed`] input, or `get spec:` /
///   `get_def:` [`StageFrame`] address, is the target whose own spec or def
///   raised the error — or, when a [`FileEvalFailed`] is on the chain, that
///   file, entered through it; a credential whose `present` names what it
///   does not have ([`PresentDefect`](crate::engine::credential::PresentDefect))
///   counts as such a frame: its declaration's defect, not its consumer's;
///   so does the credential whose source closes a credential loop
///   ([`CredentialLoop`](crate::engine::credential::CredentialLoop)), and
///   a credential's producer target whose run failed
///   ([`ProducerRunFailed`](crate::engine::credential::ProducerRunFailed)):
///   its exit is its own, as a failing dependency's is, never its consumer's;
/// - else the error is `addr`'s own (or its file's, for a requested target
///   in a source file that did not evaluate).
///
/// Only the spec and def boundaries name whose error it is: `link`, `meta`,
/// `execute` and `run` frames are added by the target doing the work, over
/// errors that may be an input's, which the frames above already name.
fn blame(addr: &Addr, e: &anyhow::Error) -> (Culprit, Addr) {
    let ChainBlame {
        missing,
        frame,
        file,
    } = chain_blame(e);
    if let Some(m) = missing {
        return (Culprit::Target(m.declarer.clone()), m.declarer.clone());
    }
    let entry = frame.unwrap_or(addr).clone();
    match file {
        Some(f) => (Culprit::File(Arc::clone(&f.file)), entry),
        None => (Culprit::Target(entry.clone()), entry),
    }
}

/// What the frames of a failure say about whose it is, innermost of each
/// kind: the walk [`blame`] decides from.
struct ChainBlame<'a> {
    missing: Option<&'a MissingDep>,
    frame: Option<&'a Addr>,
    file: Option<&'a FileEvalFailed>,
}

fn chain_blame(e: &anyhow::Error) -> ChainBlame<'_> {
    let mut out = ChainBlame {
        missing: None,
        frame: None,
        file: None,
    };
    for f in hcore::hmemoizer::frames(e) {
        if let Some(m) = f.downcast_ref::<MissingDep>() {
            out.missing = Some(m);
        }
        if let Some(i) = f.downcast_ref::<InputDefFailed>() {
            out.frame = Some(&i.input);
        }
        if let Some(s) = f.downcast_ref::<StageFrame>()
            && matches!(s.boundary, Boundary::GetSpec | Boundary::GetDef)
        {
            out.frame = Some(&s.addr);
        }
        if let Some(x) = f.downcast_ref::<FileEvalFailed>() {
            out.file = Some(x);
        }
        if let Some(d) = f.downcast_ref::<crate::engine::credential::PresentDefect>() {
            out.frame = Some(&d.credential);
        }
        if let Some(l) = f.downcast_ref::<crate::engine::credential::CredentialLoop>() {
            out.frame = Some(&l.closing);
        }
        if let Some(p) = f.downcast_ref::<crate::engine::credential::ProducerRunFailed>() {
            out.frame = Some(&p.producer);
        }
    }
    out
}

/// The culprit [`blame`] gives `e` when its chain names one: a missing
/// dep's declarer, a file that did not evaluate, or the innermost target
/// whose spec or def raised it. `None` for an error that names no target,
/// which [`blame`] puts on the target that hit it.
pub fn culprit_on_chain(e: &anyhow::Error) -> Option<Culprit> {
    named_culprit(e).0
}

/// [`culprit_on_chain`], with the target the failure was entered through
/// when the chain names one: the declarer of a missing dep, else the
/// innermost spec or def frame.
fn named_culprit(e: &anyhow::Error) -> (Option<Culprit>, Option<&Addr>) {
    let ChainBlame {
        missing,
        frame,
        file,
    } = chain_blame(e);
    if let Some(m) = missing {
        return (Some(Culprit::Target(m.declarer.clone())), Some(&m.declarer));
    }
    match file {
        Some(f) => (Some(Culprit::File(Arc::clone(&f.file))), frame),
        None => (frame.map(|a| Culprit::Target(a.clone())), frame),
    }
}

fn failure_fate<'a>(addr: &Addr, e: &'a anyhow::Error) -> FailureFate<'a> {
    // Cancellation (every member a cancel, U39): never recorded. On the
    // chain, propagated unchanged; an aggregate of nothing but stops, a
    // fresh `CancelledError`.
    if hplugin::error::is_cancelled(e) {
        return if downcast_chain_ref::<CancelledError>(e).is_none()
            && downcast_chain_ref::<MultiError>(e).is_some()
        {
            FailureFate::Cancelled
        } else {
            FailureFate::Propagate
        };
    }

    // Cyclic dependency: a structural error detected at potentially many nodes
    // of the cycle, not a single target's own work failing. Propagate unchanged
    // so the cycle surfaces directly to the caller (and never gets masked behind
    // an `UpstreamFailed` marker or duplicated into the failure registry).
    // The requested target it reaches records it once ([`top_cycle`]).
    // Looked for through the walker, so a cycle that rides one member of an
    // aggregate (keep-going, beside another failing input) is found too:
    // regrouping that aggregate into culprits would record the cycle as a
    // target's failure, or drop it.
    if hcore::hmemoizer::find::<CycleError>(e).is_some() {
        return FailureFate::Propagate;
    }

    // "This hash-only request may not build" is a property of the request, not a
    // failure of the target. Nothing is wrong with the dep; we simply declined to
    // build it. Propagate unchanged so the caller can recognise it — the fixpoint
    // recompute treats it as "skip", and the in_place write-back guard needs to
    // say "could not confirm", not "dependency failed".
    if downcast_chain_ref::<HashUnknownError>(e).is_some() {
        return FailureFate::Propagate;
    }

    // "--shell needs one target" is a property of the request, not a failure of
    // the target that raised it — nothing ran. Propagate unchanged so a group
    // nested inside a single-member group doesn't record the user's own input
    // error as a failed target and render a failure box for something that never
    // executed.
    if downcast_chain_ref::<ShellNeedsSingleTarget>(e).is_some() {
        return FailureFate::Propagate;
    }

    // Already a collateral marker: reuse the existing root, do not record.
    if let Some(uf) = downcast_chain_ref::<UpstreamFailed>(e) {
        return FailureFate::Upstream(uf.root.clone());
    }

    // Aggregation of child failures.
    if let Some(multi) = downcast_chain_ref::<MultiError>(e) {
        // A request-shape error aggregated with `fail_fast = false` is still a
        // request error, not this target's failure. Surface it alone: every
        // sibling raised the identical one.
        for inner in &multi.0 {
            if let Some(shell) = downcast_chain_ref::<ShellNeedsSingleTarget>(inner) {
                return FailureFate::Shell(shell);
            }
        }
        // A stop beside a failure (a sibling `--fail-fast` stopped) is no
        // culprit and no failure (U39): every rule below reads the members
        // that failed. An aggregate of nothing but stops was a cancel above.
        //
        // Every failed child already a recorded marker: the real causes live
        // in the registry downstream, so collapse to a cheap marker naming
        // one.
        let markers: Option<Vec<&Culprit>> = failed(multi)
            .map(|inner| downcast_chain_ref::<UpstreamFailed>(inner).map(|u| &u.root))
            .collect();
        if let Some(first) = markers.and_then(|m| m.first().copied().cloned()) {
            return FailureFate::Upstream(first);
        }
        // Unrecorded causes (an input's def failing in `link`/`meta`, which
        // never passes through its `result_addr`): when every one of them
        // blames the same culprit, that culprit, entered through the first
        // member's entry; otherwise the aggregation is recorded against this
        // target, so no broken input is lost. Culprits alone are compared:
        // one broken file reached through two of its targets is one culprit
        // with two entries, and comparing entries too sent it to `Each`,
        // whose regrouping met the same aggregate again.
        let mut blamed = unrecorded(multi).map(|inner| blame(addr, inner));
        if let Some(first) = blamed.next()
            && blamed.all(|(culprit, _)| culprit == first.0)
        {
            let (culprit, entry) = first;
            return FailureFate::Blame { culprit, entry };
        }
        // An expansion's members are shared (D1.f), so each can be recorded
        // against its own culprit; the lead is this target when one of them
        // blames it.
        if unrecorded(multi).all(hcore::hmemoizer::is_shared) {
            let mut blamed = unrecorded(multi).map(|inner| blame(addr, inner));
            if let Some(first) = blamed.next() {
                let own = std::iter::once(first.clone())
                    .chain(blamed)
                    .find(|(c, _)| matches!(c, Culprit::Target(t) if t == addr));
                let (culprit, entry) = own.unwrap_or(first);
                return FailureFate::Each {
                    members: multi,
                    culprit,
                    entry,
                };
            }
        }
        return FailureFate::Blame {
            culprit: Culprit::Target(addr.clone()),
            entry: addr.clone(),
        };
    }

    let (culprit, entry) = blame(addr, e);
    FailureFate::Blame { culprit, entry }
}

/// `ResultEnd`'s `left_behind`: what the failure slot holds, plus whether the
/// log can be read when that was asked. The log's path is kept whether or not
/// the output streamed: a streamed box points at it (D6.1).
fn left_behind(
    slot: Option<hcore::events::LeftBehindData>,
    log_readable: Option<bool>,
) -> Option<Box<hcore::events::LeftBehindData>> {
    if slot.is_none() && log_readable.is_none() {
        return None;
    }
    let mut left = slot.unwrap_or_default();
    left.log_readable = log_readable;
    Some(Box::new(left))
}

/// The log `execute` kept for this failure: its [`FailureSlot`] on the chain,
/// put there once per run however many callers classify it. The driver's own
/// `Log` artifact is never read here — the slot is the copy.
///
/// [`FailureSlot`]: crate::engine::failure_slot::FailureSlot
fn failure_slot_log(e: &anyhow::Error) -> Option<hplugin::error::FailureLog> {
    downcast_chain_ref::<crate::engine::failure_slot::FailureSlot>(e)?
        .log
        .clone()
}

/// The `out/` of the failure slot `execute` filled for this failure, when the
/// run's `failure_out` matches were kept there.
fn failure_slot_out(e: &anyhow::Error) -> Option<std::path::PathBuf> {
    downcast_chain_ref::<crate::engine::failure_slot::FailureSlot>(e)?
        .out
        .clone()
}

/// A dependency cycle reaching a requested target's own frame (D8,
/// GRAPH-07). [`failure_fate`] propagates a cycle through every frame of it
/// unrecorded, so it is reported once: here, at the top, where the request
/// meets it. Found through the walker, as [`failure_fate`] finds it: a cycle
/// riding one member of an aggregate (beside another failing input) is
/// still the requested target's to record. Not when the error is only a
/// stop (U39): a cancel is never recorded.
fn top_cycle(is_top: bool, e: &anyhow::Error) -> bool {
    is_top && hcore::hmemoizer::find::<CycleError>(e).is_some() && !hplugin::error::is_cancelled(e)
}

/// Record a [`top_cycle`] as the requested target's own failure: the one
/// root of the cycle the request reports, counted and boxed like any other.
/// The caller announces it (the scope's end, or `fail_unscoped`'s pair).
fn record_cycle(rs: &RequestState, addr: &Addr, e: anyhow::Error) -> (anyhow::Error, bool) {
    record_culprit_ref(
        rs,
        addr,
        the_cycle(&e),
        Culprit::Target(addr.clone()),
        addr.clone(),
    )
}

/// The failure in `e` that carries the cycle, taken alone, so the cycle's
/// record is the cycle: in an aggregate (the cycle beside another failing
/// input), its siblings are other culprits' failures, recorded against
/// them, or stops. The first one in walk order when the cycle rides
/// several members (reached through two inputs), through nested and
/// shared aggregates. `e` itself when no aggregate holds it.
fn the_cycle(e: &anyhow::Error) -> &anyhow::Error {
    hcore::hmemoizer::walk(e, &mut |f| match f.downcast_ref::<CycleError>() {
        Some(_) => std::ops::ControlFlow::Break(f.level()),
        None => std::ops::ControlFlow::Continue(()),
    })
    .break_value()
    .unwrap_or(e)
}

/// At the outermost `result_addr` frame (the directly-requested target, with no
/// parent), replace the lightweight `UpstreamFailed` marker with a clone of the
/// rich recorded `TargetFailure` so direct API/library consumers get the real
/// root cause rather than "dependency failed". The CLI renders from the registry
/// instead, so this is purely about the value returned to direct callers. No-op
/// for inner frames and for non-marker errors (cancellation, cycles, …).
pub(crate) fn surface_top(is_top: bool, rs: &RequestState, e: anyhow::Error) -> anyhow::Error {
    // A cycle in an aggregate is propagated as itself (see `failure_fate`),
    // so it is not a marker to swap for a recorded failure either.
    if !is_top || hcore::hmemoizer::find::<CycleError>(&e).is_some() {
        return e;
    }
    let is_marker = downcast_chain_ref::<UpstreamFailed>(&e).is_some()
        || downcast_chain_ref::<MultiError>(&e).is_some();
    if !is_marker {
        return e;
    }
    // Prefer the rich failure for the marker's named root.
    if let Some(tf) =
        downcast_chain_ref::<UpstreamFailed>(&e).and_then(|uf| rs.get_culprit_failure(&uf.root))
    {
        return anyhow::Error::new((*tf).clone());
    }
    // Named root wasn't recorded (e.g. a link-time resolution aggregation whose
    // causes were recorded against the individual deps). Surface the first
    // recorded root cause — there is always at least one for a real failure.
    if let Some(tf) = rs.first_failure() {
        return anyhow::Error::new((*tf).clone());
    }
    e
}

impl Engine {
    /// Resolve a target's result.
    ///
    /// Every dependency-graph edge recurses through here. With task-backed
    /// request memoizers each level is its own spawned task, so per-poll
    /// stack depth is O(1) in graph depth (the two deep-chain tests pin this
    /// on an explicit 2 MiB stack); the only remaining inline recursion is
    /// the transparent-group re-inline, whose boxed frames are small (its
    /// own pinned test covers 300 levels).
    pub fn result_addr<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &'a Addr,
        outputs: OutputMatcher,
        opts: &'a ResultOptions,
    ) -> BoxedResultFuture<'a> {
        crate::engine::credential_flight::debug_assert_no_producer_flight("result_addr", addr);
        self.result_addr_impl(rs, addr, outputs, opts)
    }

    /// A dep's result as a consumer referencing it as `r` reads it (D2): the
    /// group `r` selects, or every group when it names none
    /// ([`crate::engine::meta::matcher_for`]). The one entry point for every
    /// consumer-side read (staging, approval, `${read://}`, the runner host,
    /// the transparent merge), so what a consumer can take from a dep is what
    /// its key record holds (K1). `r`'s filters are the caller's to apply.
    pub(crate) fn result_for<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        r: &'a crate::engine::driver::TargetAddr,
        opts: &'a ResultOptions,
    ) -> BoxedResultFuture<'a> {
        self.result_addr_impl(rs, &r.r#ref, crate::engine::meta::matcher_for(r), opts)
    }

    /// [`classify_failure`] for a failure `result_addr` meets outside the
    /// result scope `inner_result_addr` opens: the def that never resolved,
    /// a transparent group's own failure. Without a scope nothing announced
    /// it, so every live view (the TUI's rows and Log tab, the CI line's
    /// block, a session, a hook) missed a failure the end-of-run report then
    /// printed. When it is this target's own and this call recorded it, it
    /// gets the `ResultStart`/`ResultEnd` pair the scope would have emitted;
    /// a failure another caller recorded first was announced by that caller.
    ///
    /// A requested target (`is_top`) skipped because of another culprit (a
    /// dependency's broken source file, a group member's failure) gets the
    /// pair too, with the skipped end its scope would have had: every
    /// requested target ends (D5). Only the top frame announces it, so a
    /// dependency reached by many callers is not announced once per caller.
    pub(crate) async fn fail_unscoped(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        e: anyhow::Error,
        is_top: bool,
    ) -> anyhow::Error {
        // Announced here when it is this target's own failure. Any other
        // culprit (an input whose def failed, a source file that did not
        // evaluate) is announced by `classify_failure_fresh`'s winner.
        prime_not_found(self, rs, addr, &e).await;
        let fate = failure_fate(addr, &e);
        let cycle = top_cycle(is_top, &e);
        let own = fate.is_own(addr) || cycle;
        let skipped = match (is_top && !own).then(|| EndBlame::of(rs, addr, &fate)) {
            Some(end @ EndBlame::Skipped { .. }) => Some(end),
            _ => None,
        };
        let detail = (own || skipped.is_some())
            .then(|| crate::engine::event::ErrorDetail::for_event(&e, &rs.data));
        let (e, fresh) = if cycle {
            record_cycle(rs, addr, e)
        } else {
            classify_failure_fresh(rs, addr, e)
        };
        if let Some(end) = skipped
            && let Some(detail) = detail
        {
            rs.emit(crate::engine::event::BuildEventKind::ResultStart {
                addr: addr.format(),
            });
            rs.emit(result_end_event(rs, addr, Some(detail), end, None));
        } else if let Some(detail) = detail
            && own
            && fresh
        {
            rs.emit(crate::engine::event::BuildEventKind::ResultStart {
                addr: addr.format(),
            });
            let readable = if asks_log_readable(rs, addr) {
                Some(self.log_readable(addr).await)
            } else {
                None
            };
            let path = rs.culprit_path_strings(addr);
            rs.emit(result_end_event(
                rs,
                addr,
                Some(detail),
                EndBlame::Culprit { path, record: None }.with_record(rs, addr),
                readable,
            ));
        }
        e
    }

    #[async_recursion]
    async fn result_addr_impl(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        outputs: OutputMatcher,
        opts: &ResultOptions,
    ) -> anyhow::Result<Arc<EResult>> {
        if opts.shell && opts.interactive.is_none() {
            return Err(ShellNeedsSingleTarget::NotInteractive { addr: addr.clone() }.into());
        }
        if let Some(refusal) = shell_target_without_terminal(&rs) {
            return Err(refusal.into());
        }

        // Stop the moment the request is cancelled (Ctrl-C). Every queued
        // target in a batch enters here; bailing before spec/def resolution
        // and execution means a cancelled build doesn't start new work — it
        // just unwinds. In-flight targets that are already past this point are
        // aborted by their driver's cancellation handling.
        if rs.ctoken().is_cancelled() {
            return Err(CancelledError.into());
        }

        // Announce worker capacity once per request. Covers the single-target
        // entry (`run` of one addr) that bypasses `Engine::result`; the once-guard
        // makes the dep recursion below a no-op.
        rs.announce_request_config(self.max_workers, opts.no_scratch, || {
            self.pool_announcement()
        });

        // Single-target entry (`run` of one addr, which bypasses `Engine::result`):
        // claim the matched stream and emit the set-of-one as already-complete
        // (no `~`). The once-guard keeps this silent for dep recursion and for
        // result_addr calls under a batch `result` (which already claimed) — only
        // a genuine top-level single addr wins the claim here.
        if rs.claim_matched_stream() {
            // Where a failure's path starts (D1.e).
            rs.mark_requested(addr);
            rs.emit(crate::engine::event::BuildEventKind::Matched {
                addrs: vec![addr.format()],
                complete: true,
            });
        }

        // Directly-requested target (no parent) — the outermost frame. Used below
        // to surface the rich recorded failure to the caller instead of the
        // internal `UpstreamFailed` marker.
        let is_top = rs.parent().is_none();
        // `--frozen` is a property of the run, not of one frame: the `copy`
        // write-back fires on dependency frames too, and those resolve with
        // `ResultOptions::default()`. Record it from the only frame that carries
        // the user's options, before it resolves anything beneath it.
        if is_top {
            rs.set_frozen(opts.frozen);
        }

        // Cycle check: fires for every caller (including those awaiting an in-flight future)
        // before the memoizer blocks, preventing memoizer deadlocks on dependency cycles.
        rs.track_dep(addr).map_err(anyhow::Error::new)?;

        // Set addr as parent so all sub-calls carry the right context for cycle detection.
        // Done outside the memoizer so context setup isn't buried in the deduplication boundary.
        let rs = rs.for_build(addr.clone(), self.has_credentialed_cache());

        // Transparent targets (groups) never execute — inline their deps' results.
        // Handled before the memoizer: nothing to deduplicate for groups, and calling
        // result_addr recursively here is safe because #[async_recursion] boxes the future,
        // breaking the Send inference cycle that would occur inside the memoizer closure.
        //
        // Use _no_track: result_addr just updated `parent → addr` above and set parent=addr;
        // calling tracked get_def would try to record addr→addr (spurious self-cycle).
        let def = match Arc::clone(&self).get_def_no_track(rs.clone(), addr).await {
            Ok(def) => def,
            Err(e) => {
                let e = self.fail_unscoped(&rs, addr, e, is_top).await;
                return Err(surface_top(is_top, &rs, e));
            }
        };
        if def.target_def.transparent {
            return self
                .transparent_result(rs, addr, &def, &outputs, opts, is_top)
                .await;
        }

        // Sort Exact output names so distinct caller-side orderings of the same
        // logical output set share one memoizer entry.
        let mut key_outputs = outputs.clone();
        if let OutputMatcher::Exact(names) = &mut key_outputs {
            names.sort();
        }
        // `is_top` is part of the key: the same target can be reached both
        // top-level (is_top=true) and as a transparent-group member (is_top=false)
        // in one request, and a shared cell would have baked whichever frame won
        // the race into the result.
        //
        // What made the two frames differ was the codegen tree write-back, and it
        // no longer does: the write-back is is_top-independent and single-flights
        // on its own per-addr key (`materialize_codegen`). The key is kept
        // conservative rather than collapsed — the second variant hits the on-disk
        // cache (keyed by hashin, not is_top) so it costs a re-filter, not a
        // re-execute. Collapsing it is a separate simplification.
        let key = (AddrKey(addr.clone()), key_outputs, is_top);
        let opts = opts.clone();
        // Filled only if this call creates the cell: the read the computation
        // ran under, passed beside the memoized value rather than inside it.
        let handoff = Handoff::default();
        let res = rs
            .data
            .mem_result
            .once(
                key,
                enclose!((self => engine, rs, addr, outputs, handoff) move || async move {
                    match engine.inner_result_addr(rs.clone(), &addr, outputs, &opts).await {
                        Ok((v, read)) => {
                            *handoff.lock() = read;
                            Ok(Arc::new(v))
                        }
                        Err(e) => Err(classify_failure(&rs, &addr, e)),
                    }
                }),
            )
            .await
            .map_err(unwrap_arc_err);

        match res {
            // The cell keeps the result unguarded; this caller's copy carries
            // the read for as long as its artifacts live. See `GuardSlot`.
            Ok(v) => {
                let handed = handoff.lock().take();
                v.claim(&self, &rs, handed).await.map_err(|e| {
                    // A failed claim (the revision changed under a lapsed read,
                    // a cancelled re-acquire) is this addr's failure, classified
                    // like the computation's own.
                    surface_top(is_top, &rs, classify_failure(&rs, addr, e))
                })
            }
            // The scope's end already announced it (an own failure's end:
            // no root named, not a stop); the record makes it the run's.
            Err(e) if top_cycle(is_top, &e) => {
                Err(surface_top(is_top, &rs, record_cycle(&rs, addr, e).0))
            }
            Err(e) => Err(surface_top(is_top, &rs, e)),
        }
    }

    /// How many matched addrs may have a live top-level task at once.
    ///
    /// `Engine::result` used to spawn one task per matched addr as fast as the
    /// matcher yielded them, with only a cancellation check as a brake, and
    /// `result_semaphore` is acquired *inside* `execute` — downstream of spec,
    /// def, link, hashin and probe, and only on a miss. So nothing bounded the
    /// resolve pipeline itself: a hundred thousand targets meant a hundred
    /// thousand live boxed `#[async_recursion]` state machines, a hundred
    /// thousand jobs queued against the blocking pool's `2 * cores` threads, and
    /// a hundred thousand wakers in one global mutex — all before a single target
    /// was known to need building.
    ///
    /// **Sized against what is downstream, not against the target count.** The
    /// work a resolution actually does is bounded elsewhere and none of those
    /// bounds scale past a few dozen: the sqlite read pool and pipe budget are
    /// `max(2 * parallelism, 64)`, the blocking pool is `2 * cores` threads, and
    /// the remote cache has its own per-cache request split. Admitting far past
    /// them does not buy concurrency, it buys queue — which is the thing being
    /// fixed. Eight times the execute width leaves ample margin for slow
    /// resolutions not to idle the execute permits (`Engine::labels`, the
    /// adjacent stream-consuming walk, bounds at `2 * cores`), while staying in
    /// the neighbourhood of the machinery underneath.
    ///
    /// Clamped at both ends: the floor keeps a small `--jobs` from serialising
    /// resolution, and the ceiling keeps a large one from handing
    /// `Semaphore::new` an absurd number.
    ///
    /// This does **not** make request memory `O(limit)`. `query`'s `seen` set,
    /// the `ok` batch, the `mem_result` cells and the recursive dep fan-out are
    /// all structurally `O(matched)` — and so is the peak flock-fd count, since
    /// a read guard rides on the artifact and lives as long as anything holds
    /// it, so this bounds the rate of acquisition and not the count. What it
    /// bounds is live *task* state, blocking-queue depth, and waker churn.
    pub(crate) fn top_level_spawn_limit(fan_out: usize) -> usize {
        fan_out.saturating_mul(8).clamp(16, 2048)
    }

    /// Fold one finished top-level task into the batch's outcome.
    ///
    /// Shared by the reap inside the admission loop and the final drain, because
    /// the two must not diverge: fail-fast semantics, the treatment of
    /// cancellation as stop-fallout rather than a failure, and "the first
    /// failure wins" are all decided here, and a second copy would be a second
    /// place for them to drift.
    fn classify_joined(
        joined: Result<(Addr, anyhow::Result<Arc<EResult>>), tokio::task::JoinError>,
        fail_fast: bool,
        rs: &Arc<RequestState>,
        ok: &mut Vec<Arc<EResult>>,
        errors: &mut Vec<(Addr, anyhow::Error)>,
        fatal: &mut Option<anyhow::Error>,
    ) {
        let (addr, res) = match joined {
            Ok(pair) => pair,
            // A task panicked (we never abort them). Capture it, signal stop, and
            // let the caller keep draining the rest — never propagate via `?`,
            // which would drop the JoinSet.
            Err(join_err) => {
                if fatal.is_none() {
                    *fatal = Some(anyhow::Error::new(join_err).context("result task panicked"));
                    rs.ctoken().cancel();
                }
                return;
            }
        };
        match res {
            Ok(v) => ok.push(v),
            Err(e) if hplugin::error::is_cancelled(&e) => {
                // Cancellation is stop-fallout, not a genuine failure: the token
                // is cancelled, so we surface a single `CancelledError` after
                // draining rather than recording it per-addr.
            }
            Err(e) => {
                if !fail_fast {
                    errors.push((addr, e));
                } else if fatal.is_none() {
                    // Fail-fast: tell everything to stop, then wait for it.
                    // Failures landing after we signalled don't override it.
                    *fatal = Some(e);
                    rs.stop_for_fail_fast();
                }
            }
        }
    }

    /// Resolve every addr a matcher selects, admitting a bounded number at a
    /// time (see `top_level_spawn_limit`).
    ///
    /// # Two invariants keep the admission bound deadlock-free
    ///
    /// Neither is enforced by the type system, and breaking either one wedges a
    /// build rather than slowing it, so they are written down here:
    ///
    /// 1. **This function is only ever called from the top of a request** —
    ///    today `src/commands/run.rs` and the testkit harness, and nothing
    ///    else. It must never be reached from inside a running resolution (a
    ///    plugin entry point, a batch-within-a-batch): a permit holder that
    ///    re-entered here would be waiting for a permit it can only release by
    ///    finishing, which is a deadlock with no diagnostic. Every re-entrant
    ///    path goes to [`Engine::result_addr`] instead — provider callbacks via
    ///    `EngineProviderExecutor::result`, dep fan-out via `execute.rs`, and
    ///    the transparent-group re-inline — and none of them take a permit.
    ///
    /// 2. **The permit is taken around the *spawn*, never lower.** Gating
    ///    `result_addr` (or `execute`) on the same semaphore would put a permit
    ///    holder behind a permit request. `result_semaphore` is deliberately
    ///    acquired inside `execute` instead, for the diamond-deadlock reason
    ///    documented there.
    ///
    /// Together these give the property the bound relies on: **no holder of a
    /// permit is ever waiting for one.** A matched addr that is also some other
    /// target's dep does *not* wait for its own admission — `hmemoizer::Cell`
    /// elects a driver per poll, so the parent computes it inline in its own
    /// task, and the admission loop later hits the same memoized cell.
    pub async fn result(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        matcher: &Matcher,
        outputs: OutputMatcher,
        opts: &ResultOptions,
    ) -> anyhow::Result<BatchResult> {
        let mut opts = opts.clone();
        // Refused once, before anything resolves, rather than once per matched
        // target by `result_addr_impl`.
        if let Some(refusal) = shell_target_without_terminal(&rs) {
            return Err(refusal.into());
        }
        // First leg of the one-target rule: a selection is many targets, so no
        // target gets the terminal (see the transparent-group gate in
        // `result_addr_impl` for the full rationale). Bare `--shell` has nothing
        // to attach to once it is gone, so refuse it here — once, naming the
        // selection — rather than letting every matched target hit the
        // "non-interactive mode" guard below and tell a user sitting at a
        // terminal that they are not on one.
        //
        // `--shell=ADDR` is the answer to that refusal and is not caught by it:
        // it names the one target that gets the terminal, so the selection is no
        // longer ambiguous. Clearing `opts.interactive` is still right — the
        // shell target's terminal rides on the request, and every *other*
        // matched target must remain non-interactive.
        if !matches!(matcher, Matcher::Addr(_)) {
            if opts.shell && opts.interactive.is_some() {
                return Err(ShellNeedsSingleTarget::Selection {
                    query: hmodel::htquery::format(matcher),
                }
                .into());
            }
            opts.interactive = None;
        }

        // Announce worker capacity up front so the client can paint a fixed
        // worker-slot indicator before any execute lands.
        rs.announce_request_config(self.max_workers, opts.no_scratch, || {
            self.pool_announcement()
        });

        let fail_fast = rs.fail_fast();
        let mut set: JoinSet<(Addr, anyhow::Result<Arc<EResult>>)> = JoinSet::new();

        // Only the first/top-level `result` streams the matched set. Inner
        // invocations sharing this request's data stay silent — re-emitting
        // would inflate the client's matched count and trip `complete` early.
        let owns_matched = rs.claim_matched_stream();

        // Advertise the matched line up front (provisional, empty set) so the
        // client paints "~0" the instant the query starts, instead of waiting
        // for the first match to stream — the matcher walk can take a while.
        if owns_matched {
            rs.emit(crate::engine::event::BuildEventKind::Matched {
                addrs: Vec::new(),
                complete: false,
            });
        }

        // Before the walk resolves anything: the walk itself can reach a
        // selected target as a dependency (a provider's `get` building through
        // it to answer a label check), and that first touch is the one that
        // decides force. See `Selection`.
        if opts.force || opts.no_scratch {
            self.install_selection(&rs, matcher, &opts).await;
        }

        // First genuine (non-cancellation) failure — from the matcher walk below
        // or from a target. We never leave either loop by `?`: returning drops
        // the `JoinSet`, and the futures the spawned tasks were driving live in
        // this request's memoizers, which the tasks hold an `Arc` back into. The
        // un-polled future keeps that cycle alive, so `RequestStateData::drop`
        // never runs: children are never signalled, and their sandboxes are never
        // enqueued for cleanup. Instead the first failure *signals* every other
        // target to stop (cancelling the request token broadcasts SIGINT to
        // running children) and we keep draining until they have all stopped by
        // themselves, then return this error.
        let mut fatal: Option<anyhow::Error> = None;
        let mut ok: Vec<Arc<EResult>> = vec![];
        let mut errors: Vec<(Addr, anyhow::Error)> = vec![];

        // See `top_level_spawn_limit`. A finished task's result stays in the
        // `JoinSet` until the drain below, but its future — the expensive part —
        // is dropped on completion, so the permit and the state machine are
        // released together.
        let spawn_limit = Arc::new(tokio::sync::Semaphore::new(Self::top_level_spawn_limit(
            self.fan_out,
        )));

        // The walk runs in its own task feeding a bounded channel, rather than
        // being driven inline by the admission loop below.
        //
        // `query` is a lazy stream with no producer of its own: polled from the
        // same loop that parks on `spawn_limit`, the whole walk — package
        // enumeration, `provider.list` (whole-package Starlark evaluation),
        // `probe_segments` — stops dead every time admission is full. That
        // silently re-couples two things that used to overlap, and it can stop
        // the walk *indefinitely*: a permit holder sitting in `gate_approval` is
        // waiting on a human. The `Matched` stream is emitted from the walk, so
        // the client's "done X / ~N" denominator would freeze with it, showing a
        // stalled count and no reason for it.
        //
        // The channel is what keeps admission bounded regardless: the walk may
        // run ahead, but only by its capacity.
        let (matched_tx, mut matched_rx) = tokio::sync::mpsc::channel::<anyhow::Result<Addr>>(
            Self::top_level_spawn_limit(self.fan_out),
        );
        // `spawn_with_cycle_ctx`, not bare `tokio::spawn`: the walk calls
        // `Memoizer::once` (packages, `probe_segments`, the `MatchShrug`
        // spec/def resolutions), and without the parent frame those calls get no
        // wait-for edge — a cycle running through them would hang instead of
        // reporting `MemoizerCycleError`.
        // The families the walk skipped (I2). Read once the walk has ended.
        let families_skipped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_family: Arc<parking_lot::Mutex<Option<Addr>>> = Arc::default();
        let walk = hcore::hmemoizer::spawn_with_cycle_ctx(
            enclose!((self => engine, rs, owns_matched, families_skipped, first_family) {
                let matcher = matcher.clone();
                let discovery = opts.discovery.clone();
                let confirm_limit = Self::top_level_spawn_limit(engine.fan_out);
                async move {
                    let gaps = discovery.gaps().cloned();
                    // A match selected on its listed labels comes out of the walk
                    // unresolved. It is resolved here, many at once, on the real
                    // request state — exactly as an addr-selected run
                    // (`heph r //a //b`) resolves its targets, since every
                    // survivor is a top-level target this request builds anyway.
                    // What the walk's speculative state guards against is a
                    // *rejected* candidate leaving edges in the shared graph,
                    // and a listed reject is never resolved.
                    //
                    // Confirmed *before* it is announced or admitted: a provider
                    // may list a target it cannot resolve (go lists `test` in
                    // every package and only `go list` knows whether there are
                    // tests), and such a phantom must neither inflate the
                    // matched denominator nor fail the run — whether a label or
                    // a package (`//pkg/...`) selected it. Only an addr named
                    // outright skips the check. Confirmed in submission order
                    // (`FuturesOrdered`), so the admission order is still the
                    // walk's order.
                    //
                    // A family is skipped here, before the entrypoint check
                    // (I2), and counted for the summary.
                    //
                    // A confirmation is a provider `get`, which can build (go's
                    // runs `go list`), so it is drained like a spawned target:
                    // however the walk stops, the confirmations already in
                    // flight finish under their own power — the request is
                    // cancelled by then — before this task ends, and `result`
                    // waits for this task. Dropped mid-poll, a `get` would
                    // never be told to stop, and its child process would skip
                    // `interrupt_child`'s SIGINT/grace.
                    // Boxed so `drop(addrs)` below really drops the walk.
                    let mut addrs = Box::pin(Arc::clone(&engine).query_families(
                        rs.clone(),
                        &matcher,
                        discovery,
                        true,
                    ));
                    let mut confirming = futures::stream::FuturesOrdered::new();
                    let mut addrs_done = false;
                    loop {
                        if addrs_done && confirming.is_empty() {
                            break;
                        }
                        tokio::select! {
                            biased;
                            // The consumer stopped enqueuing (cancelled, or a
                            // fatal landed): stop walking rather than keep
                            // evaluating packages.
                            () = matched_tx.closed() => break,
                            Some(confirmed) = confirming.next(), if !confirming.is_empty() => {
                                let confirmed: anyhow::Result<crate::engine::query::Confirmed> =
                                    confirmed;
                                match confirmed {
                                    Ok(crate::engine::query::Confirmed::Selected(addr)) => {
                                        // Announce each match as it resolves so the
                                        // client can render a provisional "done X /
                                        // ~N" that grows while the matcher streams.
                                        if owns_matched {
                                            // Where a failure's path starts (D1.e).
                                            rs.mark_requested(&addr);
                                            rs.emit(crate::engine::event::BuildEventKind::Matched {
                                                addrs: vec![addr.format()],
                                                complete: false,
                                            });
                                        }
                                        if matched_tx.send(Ok(addr)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Ok(crate::engine::query::Confirmed::Dropped) => {}
                                    Ok(crate::engine::query::Confirmed::Family(addr)) => {
                                        tracing::debug!(
                                            addr = %addr.format(),
                                            "a family: skipped by the selection"
                                        );
                                        families_skipped
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        let mut first = first_family.lock();
                                        if first.as_ref().is_none_or(|f| addr_before(&addr, f)) {
                                            *first = Some(addr);
                                        }
                                    }
                                    Err(e) => {
                                        drop(matched_tx.send(Err(e)).await);
                                        break;
                                    }
                                }
                            }
                            next = addrs.next(), if !addrs_done && confirming.len() < confirm_limit => {
                                match next {
                                    Some(Ok((addr, family))) => confirming.push_back(
                                        Arc::clone(&engine).confirm_match(
                                            rs.clone(),
                                            gaps.clone(),
                                            &matcher,
                                            addr,
                                            family,
                                        ),
                                    ),
                                    Some(Err(e)) => {
                                        drop(matched_tx.send(Err(e)).await);
                                        break;
                                    }
                                    None => addrs_done = true,
                                }
                            }
                        }
                    }
                    // The walk itself is dropped, not drained: see the note
                    // where `result` waits for this task.
                    drop(addrs);
                    while confirming.next().await.is_some() {}
                }
            }),
        );

        // Built once, not per matched addr: `cancelled()` boxes a future and
        // registers a waker in a shared map, and it resolves at most once.
        let mut cancelled = rs.ctoken().cancelled();
        // Whether the loop ended because the walk did, rather than by breaking.
        let mut walk_finished = false;
        // How many matched addrs were admitted: the selection's size once the
        // walk finished, which an entrypoint's refusal names (R18).
        let mut admitted = 0usize;
        loop {
            let Some(next) = matched_rx.recv().await else {
                walk_finished = true;
                break;
            };
            let addr = match next {
                Ok(addr) => addr,
                // The matcher walk itself failed. Stop enqueuing, signal the
                // already-spawned targets, and fall through to the drain. A
                // broken source file is the file's failure, recorded as one.
                Err(e) => {
                    fatal = Some(blame_walk_failure(&rs, matcher, e));
                    rs.ctoken().cancel();
                    break;
                }
            };
            // Stop enqueuing new targets once cancelled — don't keep draining
            // the matcher and spawning work that would immediately bail.
            if rs.ctoken().is_cancelled() {
                break;
            }
            // Admission control. Deadlock-free because a permit is only ever
            // taken by a *top-level* spawn: dep fan-out is resolved inline
            // inside the parent's task, and a memoizer cell is driven by
            // whichever awaiter polls it — so a matched addr that is also some
            // other target's dep is computed inside that parent and never waits
            // here. No holder of a permit is waiting for one.
            //
            // Raced against cancellation rather than only checked before it: a
            // permit holder can be parked on something slow (a human at
            // `gate_approval`, a wedged network pull), and Ctrl-C must not have
            // to wait for it to finish before this loop stops.
            let permit = tokio::select! {
                biased;
                () = &mut cancelled => break,
                permit = Arc::clone(&spawn_limit).acquire_owned() => match permit {
                    Ok(permit) => permit,
                    // Only possible if the semaphore were closed, and nothing
                    // closes it — but treat it like the matcher failing rather
                    // than unwrapping: stop enqueuing, drain what is running.
                    Err(e) => {
                        fatal = Some(anyhow::Error::new(e).context("acquiring a resolution slot"));
                        rs.ctoken().cancel();
                        break;
                    }
                },
            };
            // Reap whatever finished while we waited for that permit — a permit
            // only frees when a task ends, so by here at least one is joinable.
            //
            // This is what keeps fail-fast working. Admission is now gated on
            // completions, so the drain below cannot start until the last addr
            // has been admitted; leaving classification entirely to it would
            // mean a target that failed at t=0 no longer stops the batch, and
            // every remaining target gets built before anyone notices. It also
            // holds the `JoinSet` at roughly the in-flight count instead of one
            // entry per matched addr.
            while let Some(joined) = set.try_join_next() {
                Self::classify_joined(joined, fail_fast, &rs, &mut ok, &mut errors, &mut fatal);
            }
            if fatal.is_some() {
                break;
            }
            admitted += 1;
            hcore::hmemoizer::join_set_spawn(
                &mut set,
                enclose!((self => engine, rs, opts, addr, outputs) async move {
                    // Released when this task ends, however it ends.
                    let _permit = permit;
                    // An entrypoint is invoked on its own, never as one of a
                    // selection — refused before any of it builds (I8).
                    let r = match engine.refuse_entrypoint_in_selection(&rs, &addr).await {
                        Err(e)
                            if downcast_chain_ref::<crate::engine::invoke::EntrypointNotBuildable>(
                                &e,
                            )
                            .is_some() =>
                        {
                            Err(e)
                        }
                        // A def that does not resolve is not known to be an
                        // entrypoint: the build reports it, as it does for a
                        // single addr (`heph run`), and `result_addr` announces
                        // it with a `ResultEnd` the live views show. Returned
                        // from here, it reached only the end-of-run report.
                        Ok(()) | Err(_) => engine.result_addr(rs, &addr, outputs, &opts).await,
                    };
                    (addr, r)
                }),
            );
        }
        // Closing the channel is how the walk task learns, if it broke early
        // (cancelled, or a fatal landed), that its answer is no longer wanted.
        drop(matched_rx);
        {
            // Waited for either way, and it ends promptly. On an early break the
            // request is already cancelled: the task drops its walk and only
            // drains the match confirmations it has in flight, each a provider
            // `get` that sees the cancellation — drained for the same reason as
            // the `JoinSet` below, so the *enqueue* side of Ctrl-C stays
            // immediate. On a finished walk this only collects a panic, so that
            // one is not reported as a cleanly-complete empty set.
            //
            // Read this precisely: dropping the walk stops its consumer, not the
            // discovery fan-out. `Engine::query` runs each package as its own
            // task and a dropped `JoinHandle` detaches rather than cancels, so up
            // to K whole-package Starlark evaluations that were already in
            // flight run to completion after this returns. Ctrl-C therefore
            // stops *scheduling* new package work, not the work already started.
            //
            // That is deliberate, and it is the cheaper side of the trade: a
            // detached package task drives its `mem_probe` cell to completion, so
            // the cell releases its future and the `Arc<RequestState>` inside it,
            // and the ≤K whole-package evaluations already paid for land in the
            // memoizer instead of being thrown away. The residue is bounded at K
            // because `query`'s per-package futures short-circuit on a cancelled
            // token before starting anything new.
            //
            // Detaching is no longer what *rescues* those cells, only what
            // happens to them. Before #241 a cell nobody polled kept its future
            // forever — an Arc cycle through the `RequestStateData` that owns the
            // memoizer, so the request never deregistered — and running the tasks
            // out was the only way to avoid it. `Memoizer::process` now registers
            // an interest per frame, and the last one to go on an incomplete cell
            // evicts it and drops its future (`hmemoizer::cancel_abandoned`). So
            // aborting the package tasks would be *safe* today; detaching is kept
            // because it is the better trade, not because the alternative leaks.
            // The `JoinSet` drain below stands on its own reasoning, not on this.
            if let Err(join_err) = walk.await
                && fatal.is_none()
            {
                fatal = Some(anyhow::Error::new(join_err).context("matcher walk task panicked"));
                rs.ctoken().cancel();
            }
        }

        // Keep-going's counterpart of the failed walk's blame: a named package
        // whose source file did not evaluate is the file's failure, not a gap.
        if walk_finished
            && fatal.is_none()
            && let Some(gaps) = opts.discovery.gaps()
        {
            let blamed = Arc::clone(&self)
                .blame_gapped_files(&rs, matcher, gaps, owns_matched)
                .await;
            errors.extend(blamed);
        }

        // Matcher fully resolved: mark the matched set final (drops the `~`).
        // Not on a failed walk — the set never became final, so claiming it did
        // would paint a wrong denominator over an aborting run.
        if owns_matched && walk_finished && fatal.is_none() {
            rs.emit(crate::engine::event::BuildEventKind::Matched {
                addrs: Vec::new(),
                complete: true,
            });
        }
        // The walk task has been joined: nothing adds to it now.
        let families_skipped = families_skipped.load(std::sync::atomic::Ordering::Relaxed);
        if owns_matched && families_skipped > 0 {
            rs.emit(crate::engine::event::BuildEventKind::FamiliesSkipped {
                count: families_skipped,
            });
        }

        while let Some(joined) = set.join_next().await {
            Self::classify_joined(joined, fail_fast, &rs, &mut ok, &mut errors, &mut fatal);
        }
        // Every target settled: the credentialed caches' turn-offs and skips,
        // for the end-of-run summary (D28).
        if owns_matched {
            self.report_cache_credentials(&rs);
        }

        // Only a finished walk knows the selection's size.
        if walk_finished {
            for (_, e) in &mut errors {
                let taken = std::mem::replace(e, anyhow::anyhow!("taken"));
                *e = crate::engine::invoke::EntrypointNotBuildable::name_selection(taken, admitted);
            }
        }

        if let Some(e) = fatal {
            return Err(e);
        }
        // A cancelled token (Ctrl-C, or a signalled stop) aborts the whole build
        // regardless of `fail_fast`: surface it so the caller reports an abort, not
        // success. Genuine failures collected before the stop remain in the
        // request's failure registry for rich rendering.
        if rs.ctoken().is_cancelled() {
            return Err(CancelledError.into());
        }

        Ok(BatchResult {
            ok,
            errors,
            families_skipped,
            first_family: first_family.lock().take(),
        })
    }

    /// Keep-going's counterpart of [`blame_walk_failure`] (U2, D5).
    ///
    /// A selection that names its targets by address only (`//d:t1
    /// //d:t2`), whose walk could not probe a named package because a source
    /// file did not evaluate, recorded that package as a gap, and nothing in
    /// it ran. Every named address there is the file's. The file is recorded
    /// once, entered through the first of them, and announced as
    /// `FileFailed`. Each address is matched and ends as a target of a broken
    /// file does when it is built: a duplicate end naming the file. The
    /// package is then accounted for, so its gap is withdrawn.
    ///
    /// Any other gap is left as the walk recorded it, and so is every gap of
    /// a selection that names a label or a package: what else the package
    /// held is unknown. Returns each blamed address with its marker, for the
    /// batch's errors. The probe is memoized, so this evaluates nothing the
    /// walk did not.
    async fn blame_gapped_files(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        matcher: &Matcher,
        gaps: &crate::engine::discovery::Gaps,
        owns_matched: bool,
    ) -> Vec<(Addr, anyhow::Error)> {
        fn named_only(m: &Matcher, out: &mut Vec<Addr>) -> bool {
            match m {
                Matcher::Addr(a) => {
                    out.push(a.clone());
                    true
                }
                Matcher::Or(ms) => ms.iter().all(|m| named_only(m, out)),
                _ => false,
            }
        }
        use crate::engine::event::{BuildEventKind, ErrorDetail};
        let mut named = Vec::new();
        if gaps.is_empty() || rs.ctoken().is_cancelled() || !named_only(matcher, &mut named) {
            return Vec::new();
        }
        let mut seen = rustc_hash::FxHashSet::default();
        let mut blamed = Vec::new();
        for addr in named {
            if !seen.insert(addr.clone()) {
                continue;
            }
            let Err(e) = Arc::clone(&self).probe_segments(rs, &addr.package).await else {
                continue;
            };
            if hplugin::error::is_cancelled(&e)
                || hcore::hmemoizer::find::<FileEvalFailed>(&e).is_none()
            {
                continue;
            }
            let addr_str = addr.format();
            rs.mark_requested(&addr);
            if owns_matched {
                rs.emit(BuildEventKind::Matched {
                    addrs: vec![addr_str.clone()],
                    complete: false,
                });
            }
            rs.emit(BuildEventKind::ResultStart {
                addr: addr_str.clone(),
            });
            let detail = ErrorDetail::for_event(&e, &rs.data);
            let end = EndBlame::of(rs, &addr, &failure_fate(&addr, &e));
            let (marker, _) = classify_failure_fresh(rs, &addr, e);
            let end = end.with_record(rs, &addr);
            rs.emit(result_end_event(rs, &addr, Some(detail), end, None));
            gaps.withdraw(
                crate::engine::discovery::Stage::Probe,
                &crate::engine::discovery::GapScope::Package(addr.package.clone()),
            );
            blamed.push((addr, marker));
        }
        blamed
    }

    /// Scope this request's `--force` / `--no-scratch` to `matcher`. See
    /// [`Selection`](crate::engine::request_state::Selection).
    ///
    /// Reads the same memoized per-provider package lists the walk is about to
    /// read, so it walks the workspace no more than the walk alone would. A
    /// provider whose listing fails contributes no packages: none of its
    /// targets is selected, and the walk reports the failure from the same
    /// cell. Nothing here can fail, which is the point — an `Err` inside the
    /// per-addr cell would have no good answer, and "not forced" is the
    /// defect this exists to fix.
    async fn install_selection(
        &self,
        rs: &Arc<RequestState>,
        matcher: &Matcher,
        opts: &ResultOptions,
    ) {
        let packages = self
            .provider_packages(matcher, rs)
            .await
            .into_iter()
            .filter_map(Result::ok)
            .collect();
        rs.install_selection(crate::engine::request_state::Selection::new(
            matcher.clone(),
            packages,
            opts.force,
            opts.no_scratch,
        ));
    }

    async fn inner_result_addr(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        outputs: OutputMatcher,
        opts: &ResultOptions,
    ) -> anyhow::Result<(MemoResult, Option<Arc<ResultReadGuard>>)> {
        let addr_str = addr.format();
        let end_addr = addr.clone();
        let end_rs = Arc::clone(&rs);
        // Whether `heph log` would find this target's log, asked when its own
        // failure ends the scope: `ResultEnd` carries the answer, so a
        // consumer printing the failure as it happens points at the log on
        // the answer the end-of-run box would have used. Never on success, and
        // never for collateral (a marker, thousands of them).
        let readable: Arc<std::sync::OnceLock<bool>> = Arc::default();
        let end_readable = Arc::clone(&readable);
        // The root a collateral failure names, or a culprit's path, decided
        // by the classifier's own rule when the scope fails, before its end
        // is built.
        let blame: Arc<parking_lot::Mutex<EndBlame>> = Arc::default();
        let end_blame = Arc::clone(&blame);
        let fate_rs = Arc::clone(&rs);
        let log_engine = Arc::clone(&self);
        let prime_engine = Arc::clone(&self);
        crate::engine::event::emit_scope_with(
            &rs,
            crate::engine::event::BuildEventKind::ResultStart {
                addr: addr_str.clone(),
            },
            // The one scope that carries structured detail: `ResultEnd` is where
            // a consumer learns a target's outcome, so it is where `upstream_of`
            // (root vs collateral), the exit status, the log tail and a timeout
            // belong.
            move |error| {
                let blame = std::mem::take(&mut *end_blame.lock());
                result_end_event(
                    &end_rs,
                    &end_addr,
                    error,
                    blame,
                    end_readable.get().copied(),
                )
            },
            |e| {
                let fate = failure_fate(addr, &e);
                // A skipped target names its culprit's address (the culprit
                // target, or the address that led into a broken file, with
                // the file beside it); a culprit's own end, its path.
                let end = EndBlame::of(&fate_rs, addr, &fate);
                let own = fate.is_own(addr);
                // Classified here, inside the scope, so its end knows whether
                // this scope won the culprit's claim (D1.d): a culprit's own
                // end that lost it (another scope of the same target, or a
                // dependent that announced it first) closes non-announcing.
                let (e, fresh) = classify_failure_fresh(&fate_rs, addr, e);
                *blame.lock() = if own && !fresh {
                    EndBlame::Duplicate { file: None }
                } else {
                    end.with_record(&fate_rs, addr)
                };
                let more =
                    (own && fresh && asks_log_readable(&fate_rs, addr)).then_some(async move {
                        // Set once: this scope ends once.
                        let _first: Result<(), bool> =
                            readable.set(log_engine.log_readable(addr).await);
                    });
                (e, more)
            },
            primed(
                async {
                    // Use _no_track: result_addr set parent=addr before entering the memoizer,
                    // so tracked variants would record addr→addr.
                    let spec = Arc::clone(&self)
                        .get_spec_no_track(rs.clone(), addr)
                        .await?;
                    let def = Arc::clone(&self).get_def_no_track(rs.clone(), addr).await?;

                    // Computed once, here, and read from `ExecuteOptions` by both
                    // places that decide cacheability — the per-addr cell and the
                    // fixpoint check — so they cannot disagree. On a forced selector
                    // run every caller of a selected addr gets the same answer,
                    // whichever reaches the per-addr cell first; see `Selection`.
                    let (force, no_scratch) = match rs.selection() {
                        Some(sel) => {
                            sel.effective(opts.force, opts.no_scratch, addr, &spec, &def.target_def)
                        }
                        None => (opts.force, opts.no_scratch),
                    };

                    // `link` and `meta` operate on disjoint data once `def` is known: link
                    // resolves output names + filter checks across the input list; meta
                    // recursively walks inputs to compute hashin. Run them concurrently
                    // via `tokio::join!` so the shorter one isn't gated on the longer.
                    // Uses `join!` (stack-pinned futures, no per-branch boxing) rather
                    // than `try_join_all` — overhead is negligible on the hot path.
                    let link_fut = Arc::clone(&self).link(rs.clone(), def.target_def.clone());
                    let meta_fut = Arc::clone(&self).meta(rs.clone(), addr);
                    let (link_res, meta_res) = tokio::join!(link_fut, meta_fut);
                    let def = Arc::new(link_res.stage(Boundary::Link, addr)?);
                    let meta = meta_res.stage(Boundary::Meta, addr)?;

                    let output_names = match outputs {
                        OutputMatcher::None => anyhow::Ok(Vec::<String>::new()),
                        OutputMatcher::All => Ok(def.target.output_names()),
                        OutputMatcher::Exact(names) => {
                            for name in &names {
                                if !def.target.outputs.iter().any(|o| o.group == *name) {
                                    anyhow::bail!("output not found: {}", name);
                                }
                            }

                            Ok(names)
                        }
                    }?;

                    // Who gets the terminal, and who is entered instead of run.
                    //
                    // The single chokepoint: this is the only `ExecuteOptions` built
                    // from a frame's options (`resolve_locked` only copies this
                    // one into its memoized cell). Whether this frame holds the
                    // terminal is `frame_gets_terminal`'s answer — the same call
                    // `classify_failure` reads — so the two cannot drift.
                    //
                    // Reading `--shell=ADDR` from the request rather than from `opts`
                    // is what lets it reach a target that is only a *dependency*, and
                    // what makes the answer independent of which frame won the
                    // addr-keyed `mem_locked_result` race (see `ShellTarget`). When
                    // one is named, no other addr may hold a terminal at all —
                    // that is the at-most-one-terminal invariant, restated for the
                    // form that names its target instead of inferring it.
                    let gets_terminal = frame_gets_terminal(&rs, addr, opts);
                    let (shell, interactive) = match rs.shell_target() {
                        // The addressed form: the terminal is the request's, and the
                        // frame that holds it is the one entered.
                        Some(target) => (
                            gets_terminal,
                            target.terminal.clone().filter(|_| gets_terminal),
                        ),
                        // The bare form: the frame's own options, which only the
                        // selected target's frame carries.
                        None => (
                            opts.shell,
                            opts.interactive.clone().filter(|_| gets_terminal),
                        ),
                    };

                    let result = self
                        .execute_and_cache(
                            rs.clone(),
                            output_names,
                            &ExecuteOptions {
                                hashin: &meta.hashin,
                                spec: &spec.spec,
                                def: &def,
                                force,
                                interactive,
                                shell,
                                no_scratch,
                            },
                        )
                        .await?;

                    // Telemetry: artifact count + per-artifact sizes aren't on the
                    // event stream, so record them here once the result is in hand.
                    // Counts every resolved target across the process; the opt-out
                    // only gates whether the snapshot is sent.
                    let artifacts = &result.0.eresult.artifacts;
                    htelemetry::telemetry::record_artifacts(
                        artifacts.len() as u64,
                        artifacts.iter().filter_map(|a| a.byte_size()),
                    );

                    Ok(result)
                },
                &prime_engine,
                &rs,
                addr,
            ),
        )
        .await
    }

    /// Acquire a lock guard, surfacing a "waiting on lock" notice (with the
    /// holder's pid) if the wait outlasts [`RESULT_LOCK_NOTICE`]. The notice is
    /// purely informational; the wait continues until acquired or cancelled.
    ///
    /// `hashin` names the revision the guard covers, when it covers one. With
    /// no pid to name, it lets the notice say the wait is on *readers* of that
    /// revision — another command still using its output — rather than on an
    /// unknown holder.
    pub(crate) async fn acquire_with_notice<G>(
        &self,
        rs: &Arc<RequestState>,
        addr: &Addr,
        hashin: Option<&str>,
        lock_fut: impl Future<Output = anyhow::Result<G>>,
    ) -> anyhow::Result<G> {
        tokio::pin!(lock_fut);
        match tokio::time::timeout(RESULT_LOCK_NOTICE, &mut lock_fut).await {
            Ok(res) => res.with_context(|| format!("acquiring result lock for {addr}")),
            Err(_elapsed) => {
                let addr_str = addr.format();
                let (holder_pid, in_use_by_readers) = self.result_lock().wait_holder(addr, hashin);
                crate::engine::event::emit_scope(
                    rs,
                    crate::engine::event::BuildEventKind::ResultLockWaitStart {
                        addr: addr_str.clone(),
                        holder_pid,
                        in_use_by_readers,
                    },
                    move |_| crate::engine::event::BuildEventKind::ResultLockWaitEnd {
                        addr: addr_str,
                    },
                    async { (&mut lock_fut).await },
                )
                .await
                .with_context(|| format!("acquiring result lock for {addr}"))
            }
        }
    }

    /// Parse the def's `resources` against the engine's pools into the
    /// [`Demand`](hplugin::driver::Demand) admission reads: every declared pool
    /// must be one the engine has, and each amount is parsed in its pool's
    /// unit. Called from `get_def_inner` beside
    /// [`validate_approval`](Self::validate_approval), so a bad declaration
    /// fails at definition time, on every path. A pool at capacity 0 exists (a
    /// run sets it), so it passes here and fails only at admission.
    pub(crate) fn validate_resources(
        &self,
        addr: &Addr,
        resources: &hplugin::driver::Resources,
    ) -> anyhow::Result<hplugin::driver::Demand> {
        // A def that declares nothing pays one branch and no allocation.
        if resources.is_empty() {
            return Ok(hplugin::driver::Demand::default());
        }
        if let Some((pool, _)) = resources
            .iter()
            .find(|(p, _)| crate::engine::resource_pool::is_engine_owned(p.as_str()))
        {
            // Only `sandbox` is engine-owned (`is_engine_owned`), so the
            // remedy names it literally.
            anyhow::bail!(
                "{addr} declares resources.{pool}, but every managed run (exec, bash) takes one \
                 sandbox slot on its own, held until its sandbox is removed. Remove {pool} from \
                 the target's resources; to bound sandbox use, size the pool with \
                 --resource sandbox=<n> or `resources: {{sandbox: <n>}}` in .hephconfig"
            );
        }
        if let Some((pool, amount)) = resources
            .iter()
            .find(|(p, _)| !self.pools.is_pool(p.as_str()))
        {
            // The entry to add, in the unit the amount is written in: a
            // shorthand is a count, so `"8G"` needs `{unit: bytes, …}` spelled.
            use hcore::capacity::Unit;
            let declare = [Unit::Count, Unit::Bytes, Unit::Cpu]
                .into_iter()
                .find(|u| u.parse(amount).is_ok())
                .filter(|u| *u != Unit::Count)
                .map_or_else(
                    || "<n>".to_string(),
                    |u| format!("{{unit: {}, value: <n>}}", u.name()),
                );
            anyhow::bail!(
                "{addr} declares resources.{pool}, but {}",
                self.pools.unknown_hint(pool.as_str(), &declare)
            );
        }
        resources
            .parse(|pool| self.pools.unit(pool))
            .with_context(|| format!("{addr} declares resources"))
    }

    /// Refuse a `${resource:<pool>}` that has no grant to substitute: one
    /// whose name is pool-shaped (`[a-z][a-z0-9_]{0,63}`) but no configured
    /// pool, with a "did you mean" hint, and one naming a pool the target does
    /// not reserve (`cpu` is always reserved). A reference whose argument is
    /// not pool-shaped (`${resource:CPU}`, bash's `${resource:-x}`) is not
    /// heph's and passes untouched. The run could not do better, and only on
    /// a miss; here it fails on every path, a cache hit and `heph validate`
    /// included.
    ///
    /// `refs` are the config's references
    /// ([`deferred_refs`](Self::deferred_refs)), whose typed runtime refs this
    /// reads. A dependency's transitive env takes no reference at all; the
    /// driver refuses one in `apply_transitive`.
    pub(crate) fn validate_resource_refs(
        &self,
        addr: &Addr,
        refs: &[crate::engine::deferred::DeferredRef],
        demand: &hplugin::driver::Demand,
    ) -> anyhow::Result<()> {
        use crate::engine::deferred::RuntimeRef;
        for r in refs {
            let path = r.path.as_str();
            for rr in &r.runtime {
                let pool = match rr {
                    RuntimeRef::Resource(pool) => pool.as_str(),
                    // Checked against the target's declared endpoints, not
                    // its pools.
                    RuntimeRef::Endpoint(_) => continue,
                };
                if crate::engine::resource_pool::is_engine_owned(pool) {
                    anyhow::bail!(
                        "{addr}: `{path}` reads ${{resource:{pool}}}, but a target cannot read \
                         the {pool} pool: it is no part of a run's allotment. Remove \
                         `${{resource:{pool}}}`; to bound sandbox use, size the pool with \
                         --resource sandbox=<n>"
                    );
                }
                if !self.pools.is_pool(pool) {
                    anyhow::bail!(
                        "{addr}: `{path}` reads ${{resource:{pool}}}, but {}",
                        self.pools.unknown_hint(pool, "<n>")
                    );
                }
                if !demand.reserves(pool) {
                    let fix = if demand.declared(pool).is_some() {
                        format!(
                            "declares {pool}: 0, so it reserves none: declare an amount above 0"
                        )
                    } else {
                        format!(
                            "reserves no {pool}: add resources = {{\"{pool}\": <amount>}} to it"
                        )
                    };
                    anyhow::bail!(
                        "{addr}: `{path}` reads ${{resource:{pool}}}, but the target {fix}"
                    );
                }
            }
        }
        Ok(())
    }

    /// EP2: refuse, naming the target, a non-entrypoint that declares
    /// `endpoints` or whose config holds a claimed `${endpoint:…}` (ED19:
    /// any field, a template's vars included, since the walk covers the whole
    /// config); a `${endpoint:x}` with no `x` declared; and a declared
    /// endpoint no field references (ED9).
    ///
    /// `refs` are the config's references
    /// ([`deferred_refs`](Self::deferred_refs)); a credential declaration's
    /// are refused on their own ([`refuse_in_credential`]).
    ///
    /// [`refuse_in_credential`]: crate::engine::deferred::refuse_in_credential
    pub(crate) fn validate_endpoint_refs(
        addr: &Addr,
        refs: &[crate::engine::deferred::DeferredRef],
        declared: &[hplugin::provider::EndpointSpec],
        entrypoint: bool,
    ) -> anyhow::Result<()> {
        use crate::engine::deferred::RuntimeRef;
        let mut used = std::collections::BTreeSet::new();
        for r in refs {
            for rr in &r.runtime {
                let name = match rr {
                    RuntimeRef::Endpoint(name) => name,
                    RuntimeRef::Resource(_) => continue,
                };
                if !entrypoint {
                    anyhow::bail!(
                        "{addr}: `{}` reads ${{endpoint:{name}}}, but only an entrypoint \
                         (`entrypoint = True`) has endpoints: a build target is never bound to a \
                         client. Remove the reference; a shell variable that means bash's \
                         `${{endpoint:…}}` substring needs another name",
                        r.path
                    );
                }
                if !declared.iter().any(|e| e.name == *name) {
                    anyhow::bail!(
                        "{addr}: `{}` reads ${{endpoint:{name}}}, but the target declares {}: \
                         add endpoints = {{\"{name}\": heph.core.endpoint(protocol = …, port = \
                         …)}}",
                        r.path,
                        declared_names(declared)
                    );
                }
                used.insert(name.as_str());
            }
        }
        if !entrypoint && !declared.is_empty() {
            anyhow::bail!(
                "{addr} declares endpoints ({}), but only an entrypoint (`entrypoint = True`) has \
                 endpoints: a build target is never bound to a client",
                declared_names(declared)
            );
        }
        if let Some(unused) = declared.iter().find(|e| !used.contains(e.name.as_str())) {
            let name = &unused.name;
            anyhow::bail!(
                "{addr} declares the endpoint `{name}`, but no field references \
                 ${{endpoint:{name}}}: put it where the program takes its listen address \
                 (e.g. `--listen=${{endpoint:{name}}}`), or drop the endpoint"
            );
        }
        Ok(())
    }

    /// EP9's one engine check: an endpoint's `program` is one of the
    /// target's `deps`, not the target itself, not a family, and has a
    /// single output, a file.
    async fn validate_endpoint_programs(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &TargetDef,
        declared: &[hplugin::provider::EndpointSpec],
    ) -> anyhow::Result<()> {
        use hplugin::driver::targetdef::{InputOrigin, path::Content};
        for e in declared {
            let Some(program) = &e.program else {
                continue;
            };
            let name = &e.name;
            let refuse = |why: &str| {
                anyhow::anyhow!(
                    "{addr}: endpoint `{name}`'s program {program} {why}; `program` names a dep \
                     whose single output is the program a client debugs"
                )
            };
            if program == addr {
                return Err(refuse("is the target itself"));
            }
            let Some(dep) = def
                .inputs
                .iter()
                .find(|i| i.origin == InputOrigin::Deps && i.r#ref.r#ref == *program)
            else {
                return Err(refuse("is not one of its deps: add it to `deps`"));
            };
            let spec = Arc::clone(&self)
                .get_spec(rs.clone(), program)
                .await
                .with_context(|| format!("{addr}: endpoint `{name}`'s program"))?;
            if spec
                .meta
                .as_deref()
                .is_some_and(hplugin::provider::TargetMeta::is_family)
            {
                return Err(refuse(
                    "is a family (a required param is unbound): bind it in the address",
                ));
            }
            let pdef = Arc::clone(&self)
                .get_def(rs.clone(), program)
                .await
                .with_context(|| format!("{addr}: endpoint `{name}`'s program"))?;
            let paths = program_outputs(&pdef.target_def, dep.r#ref.output.as_deref());
            match paths[..] {
                [Content::FilePath(_)] => {}
                [_] => return Err(refuse("declares an output that is not a single file")),
                _ => {
                    return Err(refuse(&format!(
                        "declares {} outputs, not one file",
                        paths.len()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Thin per-`(outputs, is_top)` wrapper over [`resolve_locked`]. The lock
    /// dance runs at most once per addr per request (single-flighted in
    /// `resolve_locked`), producing one shared riding read.
    ///
    /// If that cell executed, it hands back the full freshly-produced set and we
    /// filter it here. On a pre-existing cache hit it hands back only the shared
    /// read, and we fetch *just this caller's* outputs from the local cache under
    /// it — so a partial/remote cache pulls only the blobs each caller asked for,
    /// never the whole output set.
    ///
    /// The codegen write-back is invoked from here — under this caller's shared
    /// riding read, and with this caller's artifacts as its starting point — but it
    /// is not *scoped* to this cell: it single-flights on its own per-addr key, so
    /// it runs once however many `(outputs, is_top)` frames of the addr reach it.
    /// See [`materialize_codegen`], which also carries the in_place write-back
    /// guard and the fixpoint registration.
    ///
    /// [`materialize_codegen`]: Self::materialize_codegen
    async fn execute_and_cache(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        outputs: Vec<String>,
        opts: &ExecuteOptions<'_>,
    ) -> anyhow::Result<(MemoResult, Option<Arc<ResultReadGuard>>)> {
        let def = opts.def;
        let (locked, handed) = self
            .clone()
            .resolve_locked(rs.clone(), &outputs, opts)
            .await?;
        // This caller's riding read, held across everything below (output
        // reads, codegen write-back) and handed on beside the result to the
        // caller that created this cell — never kept by the memoized value.
        //
        // A caller asking for no output group reads no bytes below, so it needs
        // no read: the hashouts it gets are the ones the resolution already
        // validated. Taking one anyway would cost a meta edge a `flock` and a
        // manifest read whenever the resolution's read had lapsed.
        let riding = match (&locked.guard, handed) {
            (Some(_), Some(read)) => Some(read),
            (Some(slot), None) if !outputs.is_empty() => Some(slot.hold(&self, &rs).await?),
            _ => None,
        };
        // `streamed`: whether the run this caller's artifacts came from wrote to
        // the terminal. False on a hit, which ran nothing.
        let (cached, meta, streamed): (Vec<ResultArtifact>, Arc<[ArtifactMeta]>, bool) =
            match &locked.executed {
                // This cell produced the artifacts; filter the full set to `outputs`.
                // Already `ResultArtifact`s (cache-backed or passthrough).
                Some(ex) => (ex.cached.clone(), ex.meta.clone(), ex.streamed),
                // Pre-existing hit: read only this caller's outputs under the shared
                // riding read. Silent — the shared cell already emitted the addr's
                // hit/miss event; re-emitting per caller would double-count. Reuse the
                // manifest the probe already parsed (shared across all callers of this
                // single-flight cell) instead of re-reading + re-deserializing it;
                // fall back to a fresh read only if it is somehow absent. A cache hit
                // is always cache-backed (a passthrough never wrote a manifest), so
                // every artifact maps through `from_cache`.
                None => {
                    // Destructured once for the whole arm: the same manifest that
                    // decides the read below is the one the rebuild is reconciled
                    // against, so the two can never disagree about which revision was
                    // announced.
                    let manifest = locked.manifest.as_deref();
                    let res = match (manifest, &locked.manifest_meta) {
                        (Some(manifest), Some(meta)) => {
                            // Lazy materialization: probe just the blobs THIS caller
                            // reads, and pull only those it doesn't already have.
                            // A hashout-only caller needs none, so it neither probes
                            // nor touches the network.
                            //
                            // An unservable blob answers `false` instead of failing —
                            // the entry was confirmed, then the bytes went away. Both
                            // that and a local blob that vanished fall through to
                            // `unavailable` below.
                            // The residency token is the only way to get
                            // `Established`, and it means: every blob this caller
                            // reads was just confirmed present or pulled, over exactly
                            // the set the read below walks (`needed_artifacts` defines
                            // both). So the read skips its own probe — which would have
                            // nothing to learn, and on freshly pulled keys would park a
                            // worker on the sqlite writer's next batch commit.
                            match self
                                .materialize_blobs(
                                    &rs,
                                    manifest,
                                    &locked.remote,
                                    def,
                                    opts.hashin.as_str(),
                                    &outputs,
                                )
                                .await?
                            {
                                Some(residency) => self
                                    .artifacts_from_manifest(
                                        rs.ctoken(),
                                        &def.target.addr,
                                        opts.hashin.as_str(),
                                        manifest,
                                        &outputs,
                                        residency,
                                    )
                                    .await?
                                    .map(|arts| (arts, Arc::clone(meta))),
                                None => None,
                            }
                        }
                        _ => {
                            self.clone()
                                .artifacts_from_local_cache(
                                    rs.ctoken(),
                                    def,
                                    opts.hashin.as_str(),
                                    outputs.clone(),
                                )
                                .await?
                        }
                    };
                    match res {
                        Some((cache_arts, meta)) => (
                            cache_arts
                                .into_iter()
                                .map(ResultArtifact::from_cache)
                                .collect(),
                            meta,
                            false,
                        ),
                        // The entry was confirmed but its bytes are unavailable: a
                        // remote object expired before the read, a transfer failed, or
                        // a local blob went missing. Build the target instead of
                        // failing the run — the same outcome a plain cache miss would
                        // have had, just decided later. Debug, not warn: a shared cache
                        // reclaiming an old revision mid-build is ordinary, and the
                        // rebuild is the correct response.
                        //
                        // This executes under the riding *read* lock of the revision
                        // rather than the gateway + write lock the miss path holds.
                        // The *run* itself is still exclusive per addr: `execute`
                        // takes the target's execute lock, so it cannot share the
                        // per-addr sandbox with any other build of this target. What
                        // remains open is the cache entry, a real, accepted exemption
                        // rather than a proof of safety:
                        //
                        // - In-process, the execute memoizer collapses concurrent
                        //   callers to one run, and `reconcile_rebuilt_hashouts` below
                        //   catches a rebuild that disagrees with the manifest.
                        // - Across *processes* it is not closed. Reads do not exclude
                        //   reads, so process B can be holding its own riding read of
                        //   this revision while A rebuilds. Blobs are keyed by
                        //   `(addr, hashin, name)` — by inputs, NOT by content — so A's
                        //   write lands on the same key B is reading, and
                        //   `CacheArtifact::hashout()` reports the *manifest's* recorded
                        //   hashout, which nothing re-verifies against the bytes. If the
                        //   target is not reproducible, B can read A's new bytes under
                        //   the old hashout.
                        //
                        // Closing that would mean taking the write lock here — and this
                        // branch runs while THIS request holds a riding read on the
                        // same addr, which the write acquire would block on forever
                        // (the lock is not reentrant and a read cannot upgrade). It
                        // would take restructuring, not a line, and that restructuring
                        // is the per-addr write-lock cost this path exists to avoid.
                        //
                        // Note the frequency changed with the lazy remote lookup: the
                        // trigger used to be "an eviction raced a concurrent build",
                        // and is now "a needed blob is not local and cannot be
                        // fetched" — which is every interior node of a
                        // remote-mirrored cache during a remote outage. So two
                        // processes concurrently rebuilding the same target is no
                        // longer exotic. For a hermetic target that is wasted work,
                        // not a wrong answer; the exposure is a target that is not
                        // reproducible, which is a model violation the reconcile
                        // below catches in-process. Accepted deliberately.
                        None => {
                            // A hash-only request may hash, probe and read, but must
                            // never build: the caller it is nested inside (the in_place
                            // write-back guard, the fixpoint recompute) is holding
                            // guards it cannot release until this returns. Building
                            // here would also write a revision, spawn a remote upload
                            // and enqueue a GC on its behalf. The miss path guards this
                            // at the lock acquire; this branch reaches
                            // `execute_and_cache_inner` without one, so it needs its
                            // own. Answer "unknown" and let the caller decide.
                            if rs.hash_only() {
                                return Err(HashUnknownError {
                                    addr: def.target.addr.clone(),
                                }
                                .into());
                            }
                            tracing::debug!(
                                addr = %def.target.addr,
                                hashin = opts.hashin.as_str(),
                                "cache entry confirmed but its artifacts are unavailable; rebuilding",
                            );
                            // This addr was already announced as a cache hit; take it
                            // back, once per addr however many callers land here.
                            // Every consumer (TUI, GHA, telemetry) moves one count
                            // from `was` to misses.
                            if let Some(was) = locked.take_rebuilt() {
                                rs.emit(crate::engine::event::BuildEventKind::CacheHitRebuilt {
                                    addr: def.target.addr.format(),
                                    was,
                                });
                            }
                            let ExecutedArtifacts {
                                cached,
                                meta,
                                streamed,
                            } = self
                                .clone()
                                .execute_and_cache_inner(rs.clone(), opts)
                                .await?;
                            // The revision was already accepted as a hit before this
                            // rebuild, so a dependent may already have folded the
                            // manifest's `hashout`s into its own `hashin`. If the
                            // rebuild produced different ones, that dependent's key
                            // now describes bytes that never existed — a silent wrong
                            // build. Reconcile, and fail loudly if they diverge.
                            // `Some` on every path that announced a hit. The
                            // `artifacts_from_local_cache` fallback above is the only
                            // way to arrive without one, and it cannot be reached for
                            // a pre-existing hit (which always carries its manifest).
                            if let Some(manifest) = manifest {
                                reconcile_rebuilt_hashouts(
                                    &def.target.addr,
                                    opts.hashin.as_str(),
                                    manifest,
                                    &cached,
                                )?;
                            }
                            (cached, meta, streamed)
                        }
                    }
                }
            };

        // Codegen tree reconcile: not is_top-gated — what a codegen target says
        // the tree should hold does not depend on how the run reached it. Runs on
        // every path (a cache hit on an in_place fmt must still materialize),
        // single-flighted per addr, and it fetches any codegen group this caller
        // did not ask for, so it does not depend on which frame gets here first.
        // Carries the write-back guard and the fixpoint registration, which belong
        // with the write.
        //
        // It runs outside the memoized execute, so a write-back that fails
        // after a run that streamed is marked so here, as the cache store's
        // failure is inside it (D6.1c).
        self.materialize_codegen(&rs, opts, &locked, &cached)
            .await
            .map_err(|e| crate::engine::failure_slot::RunStreamed::mark(e, streamed))?;

        // Inside `inner_result_addr`'s scope, so it lands right before this
        // target's `ResultEnd`. Every group the run produced, whichever this
        // caller asked for. Only for a run that executed: a hit sends none, so
        // a warm build pays nothing for it, and a reader that wants a hit's
        // outputs asks `Engine::output_listing`.
        if let Some(ex) = &locked.executed
            && rs.has_listeners()
        {
            rs.emit(crate::engine::event::BuildEventKind::ResultOutputs {
                addr: def.target.addr.format(),
                groups: summarize_outputs(ex.cached.iter().map(result_artifact_output)),
            });
        }

        Ok((
            MemoResult {
                eresult: Arc::new(build_eresult(cached, meta, &outputs)),
                slot: locked.guard.clone(),
            },
            riding,
        ))
    }

    /// Make every blob this caller reads local, and touch nothing else.
    ///
    /// The materialization half of a cache hit: presence was decided from the
    /// manifest alone, so residency is settled here, scoped to `outputs` (plus
    /// support files) — which is why resolving a target purely for its `hashout`
    /// probes nothing, transfers nothing, and makes no network call, even on a
    /// revision whose manifest was mirrored from a remote. Runs under the riding
    /// read lock.
    ///
    /// `None` when a needed blob is neither local nor obtainable — the caller
    /// rebuilds the target rather than failing (see the `unavailable` branch of
    /// [`execute_and_cache`](Self::execute_and_cache), which reconciles the
    /// rebuilt `hashout`s against the manifest's).
    ///
    /// Returns the [`BlobResidency`] token rather than a bool so that
    /// `Established` cannot be claimed without coming through here: the read that
    /// follows skips its own per-blob probe on the strength of this call having
    /// walked exactly [`needed_artifacts`](Self::needed_artifacts) over the same
    /// `outputs`, and a token is a harder thing to pass by accident than a `true`.
    async fn materialize_blobs(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        manifest: &Manifest,
        remote: &RemoteCell,
        def: &LinkedTargetDef,
        hashin: &str,
        outputs: &[String],
    ) -> anyhow::Result<Option<BlobResidency>> {
        let addr = &def.target.addr;
        let missing = self
            .missing_local_blobs(rs.ctoken(), addr, hashin, manifest, outputs)
            .await?;
        if missing.is_empty() {
            return Ok(Some(BlobResidency::Established));
        }

        // Something this caller reads is not local. Only now is it worth asking
        // where the revision's bytes live — once per addr, shared with every other
        // caller of this cell.
        let Some(rev) = self.remote_revision(rs, remote, def, hashin).await? else {
            return Ok(None);
        };
        // The local manifest and the remote one can disagree on blob names: a
        // `manifest-v1.borsh` an older heph mirrored names bare blobs, and the
        // remote now holds a v2 revision of the same hashin under suffixed
        // names. Such a blob is unobtainable, not a bug: rebuild.
        if let Some(name) = missing.iter().find(|name| !rev.names_blob(name)) {
            tracing::debug!(
                %addr,
                hashin,
                blob = %name,
                "remote revision does not name a blob the local manifest needs; rebuilding"
            );
            return Ok(None);
        }
        Ok(self
            .pull_missing_blobs(rs, addr, hashin, rev, missing)
            .await?
            .then_some(BlobResidency::Established))
    }

    /// The remote revision backing this hit, forcing the addr's [`RemoteCell`] if
    /// no caller has yet. Runs the lookup once per answer, not once per caller —
    /// but an errored lookup leaves the cell unset, so a later caller retries.
    ///
    /// Only the revision's own coordinates go in — never `outputs`, never
    /// `is_top`. The cell is addr-keyed and shared, so a per-caller signal
    /// entering it would let whichever caller happened to arrive first decide for
    /// the rest.
    async fn remote_revision<'a>(
        &self,
        rs: &Arc<RequestState>,
        remote: &'a RemoteCell,
        def: &LinkedTargetDef,
        hashin: &str,
    ) -> anyhow::Result<Option<&'a Arc<RemoteRevision>>> {
        let rev = remote
            .get_or_try_init(|| self.locate_remote_revision(rs, def, hashin))
            .await?;
        Ok(rev.as_ref())
    }

    /// Locate `(addr, hashin)` on the readable remotes: the body forced into
    /// [`LockedResolution::remote`], run at most once per addr per request.
    ///
    /// `None` when no remote can serve it — no readable cache, the target opted
    /// out of remote (`remote_enabled`; see the miss path in
    /// [`resolve_locked_inner`](Self::resolve_locked_inner) for why the nix driver
    /// sets it), or the revision is simply not there. A `None` here degrades the
    /// hit to a rebuild, never to an error.
    async fn locate_remote_revision(
        &self,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        hashin: &str,
    ) -> anyhow::Result<Option<Arc<RemoteRevision>>> {
        if !def.target.cache.remote() || !self.remote_caches.has_readable() {
            return Ok(None);
        }
        Ok(self
            .remote_caches
            .fetch_manifest(rs.ctoken(), &def.target.addr, hashin)
            .await
            .with_context(|| format!("locating remote revision for {} {hashin}", def.target.addr))?
            .map(Arc::new))
    }

    /// Download `missing` and nothing else.
    ///
    /// See [`pull_one_remote_blob`] for the per-blob body. Each blob is
    /// single-flighted per `(addr, hashin, name)` through the request, so two
    /// output groups needing the same support file download it once. The
    /// `RemoteCacheRead` span is emitted only when something actually transfers, so
    /// a `↓` op in the timeline always means real bytes.
    ///
    /// `false` when the remote could not serve a blob it had advertised.
    async fn pull_missing_blobs(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        hashin: &str,
        rev: &Arc<RemoteRevision>,
        missing: Vec<String>,
    ) -> anyhow::Result<bool> {
        let addr_s = addr.format();
        let hashin = hashin.to_string();
        crate::engine::event::emit_scope(
            rs,
            crate::engine::event::BuildEventKind::RemoteCacheReadStart {
                addr: addr_s.clone(),
            },
            move |error| crate::engine::event::BuildEventKind::RemoteCacheReadEnd {
                addr: addr_s,
                error: error.map(crate::engine::event::ErrorDetail::into_message),
            },
            async {
                let mut pulls = Vec::with_capacity(missing.len());
                for name in &missing {
                    let key = (AddrKey(addr.clone()), hashin.clone(), name.clone());
                    let engine = Arc::clone(self);
                    let rs_owned = Arc::clone(rs);
                    let rev = Arc::clone(rev);
                    let addr = addr.clone();
                    let hashin = hashin.clone();
                    let name = name.clone();
                    pulls.push(rs.data.mem_remote_blob.once(key, move || {
                        pull_one_remote_blob(engine, rs_owned, rev, addr, hashin, name)
                    }));
                }
                // Bounded: one in-flight pull holds a temp file plus a live
                // response stream, and a caller may have asked for many groups.
                let served: Vec<bool> = futures::stream::iter(pulls)
                    .buffered(crate::engine::remote_cache::REVISION_BLOB_CONCURRENCY)
                    .try_collect()
                    .await
                    .map_err(unwrap_arc_err)?;
                anyhow::Ok(served.into_iter().all(|ok| ok))
            },
        )
        .await
    }

    /// Single-flight the per-addr result-lock + cache-fetch/execute, keyed by
    /// `Addr` ALONE (not `outputs`/`is_top`). All `(outputs, is_top)` cells of
    /// one addr await this one cell and share its single riding read, so two
    /// sibling computations of the same addr can never both hold the
    /// non-reentrant per-addr lock (the self-deadlock this prevents).
    ///
    /// Sound because the on-disk cache is keyed by `hashin` (independent of
    /// `outputs`/`is_top`) and execution always produces the full output set:
    /// the shared cell only decides build-vs-hit and hands back one riding read.
    /// Each caller then materializes just its own outputs (see
    /// [`execute_and_cache`](Self::execute_and_cache)), so the pull stays lazy.
    ///
    /// Invariants preserved: cross-process serialization (still exactly one real
    /// flock acquire here; other processes have their own `mem_locked_result`),
    /// cross-request contention (the cell is per-`RequestStateData`), and
    /// read-pinning while in use (the riding read is a real flock read —
    /// `try_write` fails while any artifact carrying it is alive, and succeeds
    /// once the last one drops, even though the cell lives on; see
    /// [`GuardSlot`]). Only the *duplicate* same-addr acquire is removed.
    ///
    /// The cell's read is returned beside the resolution — never inside it — to
    /// the caller that created the cell; every other caller gets `None` and
    /// goes through [`GuardSlot::hold`].
    ///
    /// `reads` is what the calling frame will read. Only the cell's creator's
    /// counts, and it reaches one place: how a remote hit's blobs are proven
    /// obtainable (see [`probe_remote_revision`](Self::probe_remote_revision)).
    /// That can turn a hit into a miss when the remote lists a blob it cannot
    /// serve. Either way every caller shares the one resolution.
    async fn resolve_locked(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        reads: &[String],
        opts: &ExecuteOptions<'_>,
    ) -> anyhow::Result<(Arc<LockedResolution>, Option<Arc<ResultReadGuard>>)> {
        let addr = opts.def.target.addr.clone();
        // Filled only if this call creates the cell. See `GuardSlot`.
        let handoff = Handoff::default();
        // Owned copies so the memoizer closure is `'static`.
        let def_owned = Arc::clone(opts.def);
        let hashin = opts.hashin.clone();
        let spec = Arc::clone(opts.spec);
        // Whichever caller creates the cell decides `force` and `no_scratch` for
        // every later one. On a selector run neither is per-caller for a
        // selected target: both come from the request's `Selection` (see
        // `inner_result_addr`), so one reached first as an unforced dependency
        // is still forced here. Members of a forced transparent group still
        // inherit the flag through the call path, so for them the first caller
        // decides between a rebuild and a hit. That costs time, never a wrong
        // key: the cell is shared, so every caller sees one output, and the
        // fixpoint and write-back single-flight on their own per-addr cell.
        let force = opts.force;
        let shell = opts.shell;
        let interactive = opts.interactive.clone();
        let no_scratch = opts.no_scratch;
        let reads = reads.to_vec();

        let resolution = rs
            .data
            .mem_locked_result
            .once(
                AddrKey(addr),
                enclose!((self => engine, rs, handoff) move || async move {
                    // The shared cell is addr-keyed and output/is_top-agnostic: it
                    // decides build-vs-hit and nothing else. The codegen write-back
                    // and fixpoint storage are not here (they hang off
                    // `execute_and_cache`, single-flighted on their own per-addr
                    // key), so the one frame-dependent thing this cell runs is
                    // how a remote hit is proven (`reads`).
                    let opts = ExecuteOptions {
                        hashin: &hashin,
                        spec: &spec,
                        def: &def_owned,
                        force,
                        interactive,
                        shell,
                        no_scratch,
                    };
                    let (resolution, read) =
                        engine.resolve_locked_inner(rs, &reads, &opts).await?;
                    *handoff.lock() = read;
                    anyhow::Ok(resolution)
                }),
            )
            .await
            .map_err(unwrap_arc_err)?;
        let handed = handoff.lock().take();
        Ok((resolution, handed))
    }

    /// A local hit under `read`, from either the optimistic probe (branch A) or
    /// a contended write that found the revision built while it waited: the
    /// resolution sharing `read`, and the strong guard for the cell's creator.
    async fn local_hit(
        &self,
        rs: &RequestState,
        addr: &Addr,
        hashin: &str,
        manifest: Arc<Manifest>,
        read: ResultReadGuard,
    ) -> (Arc<LockedResolution>, Option<Arc<ResultReadGuard>>) {
        // The target resolved: its last failure is stale. Under the read.
        rs.clear_failure(&self.failure_slots, addr).await;
        let (slot, read) = GuardSlot::new(addr, hashin, Resolved::Hit(Arc::clone(&manifest)), read);
        (
            Arc::new(LockedResolution {
                guard: Some(slot),
                executed: None,
                manifest_meta: Some(manifest.artifacts_meta()),
                manifest: Some(manifest),
                remote: RemoteCell::new(),
                // Announced only outside a hash-only request (see
                // `probe_cache_manifest`), so only then is it a hit to take back.
                hit: (!rs.hash_only()).then_some(hcore::events::CacheHitKind::Local),
                rebuilt: Default::default(),
            }),
            Some(read),
        )
    }

    /// Body of the per-addr lock dance: the optimistic read → miss → drop →
    /// write → re-check → execute → downgrade → riding-read sequence (and the
    /// non-cacheable force/shell branch). Runs once per addr per request via
    /// [`resolve_locked`].
    ///
    /// Cache presence is decided at the **manifest** level, and the split must
    /// stay intact. The one download made here is a remote revision's few small
    /// blobs, for a caller about to read all of them (see
    /// [`probe_remote_revision`](Self::probe_remote_revision)):
    ///
    /// - *Presence (here):* a manifest — local, or fetched from a remote. Nothing
    ///   more: presence deliberately does **not** establish that the blobs the
    ///   manifest names are still obtainable, because proving that costs a remote
    ///   round trip per addr per run for bytes most callers never read. A manifest
    ///   carries every artifact's `hashout`, which is all a dependent needs to
    ///   compute its own `hashin`, so this answers "has this addr been built?"
    ///   while moving no output bytes. See
    ///   [`probe_cache_manifest`](Self::probe_cache_manifest).
    /// - *Materialization (per caller, in [`execute_and_cache`]):* where residency
    ///   is settled and bytes actually move. Each caller probes and pulls only the
    ///   output groups it asked for (plus support files), so a target resolved
    ///   just to feed a dependent's hash — the common case in a fully-cached
    ///   build — touches neither the disk nor the network beyond the manifest it
    ///   already has. A caller that needs bytes that are gone degrades to a
    ///   rebuild there, which is where the missing half of the old presence
    ///   guarantee is now handled.
    /// - *Hazard:* that per-caller pull writes blobs into the local cache while
    ///   holding only the riding **read** lock. The read excludes GC (whose
    ///   `try_write` fails while it is alive), and a pulled blob is a copy of the
    ///   revision a manifest already fixed, so a concurrent puller writes
    ///   identical bytes; the FS backend renames into place and the SQLite backend
    ///   writes in one transaction, so no reader ever observes a half-written blob.
    ///   (A *rebuild* under that same read lock is a stronger claim and is
    ///   written up at its own site in [`execute_and_cache`].)
    async fn resolve_locked_inner(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        reads: &[String],
        opts: &ExecuteOptions<'_>,
    ) -> anyhow::Result<(Arc<LockedResolution>, Option<Arc<ResultReadGuard>>)> {
        let def = opts.def;
        let can_cache = !opts.force && !opts.no_scratch && def.target.cache.enabled && !opts.shell;
        let addr = &def.target.addr;
        let ctoken = rs.ctoken();
        let hashin = opts.hashin.as_str();

        // Non-cacheable (force/shell): execute under an exclusive write lock —
        // serializing per addr across requests/processes.
        //
        // A shell run, or a target with caching off, writes nowhere durable and
        // returns ephemeral artifacts with no long-lived read lock. A forced (or
        // `--no-scratch`) run of a *cacheable* target is different: it rewrites
        // the durable entry at the same `(addr, hashin)`, and on a forced
        // selector run it is every selected target, wherever in the request it
        // is first resolved (see `Selection`) — so a dependent folds this
        // output's `hashout` into its own key and then stages the bytes. Without
        // a riding read, another process forcing the same addr in between could
        // rename different bytes over them (blobs are keyed by inputs, not by
        // content), and the dependent would be cached under a key that names
        // the first output while built from the second. So it downgrades to a
        // riding read exactly as the miss path below does.
        //
        // That read covers the bytes while artifacts carrying it are alive, not
        // the whole request: between the meta edge that folded the hashout and
        // the exec edge that stages the bytes, it can lapse. The exec edge then
        // re-acquires it and checks the manifest still carries the hashouts
        // this run produced ([`GuardSlot::hold`]); a non-reproducible rebuild by
        // another process in between fails the resolution with
        // `RevisionChangedError` rather than staging bytes the key never named.
        if !can_cache {
            let durable = def.target.cache.enabled && !opts.shell && !rs.hash_only();
            // pluginfs targets are pure, ephemeral filesystem reads (cache off):
            // no cross-process state to serialize and GC never touches them, so
            // the per-addr write lock is pure overhead. Skip it.
            // TODO(targetdef): expose this as an explicit flag on TargetDef
            // (e.g. `needs_lock`) instead of hardcoding the fs driver name here.
            let skip_lock = opts.spec.driver == hbuiltins::pluginfs::DRIVER_NAME;
            let write = if skip_lock {
                None
            } else {
                // Hash-only requests may take THIS write lock, unlike the
                // cacheable paths below. The self-deadlock they guard against
                // needs the outer request to be riding a read guard on the
                // addr, and the resolutions a hash-only request can reach here
                // hand out no guard at all: it never carries `force` or
                // `no_scratch` (no `Selection` reaches it either), so only a
                // cache-off or shell target lands in this branch, and those keep
                // `guard: None` below. By the time a nested recompute runs, the
                // outer request holds nothing here. Blanket-refusing made the
                // in_place write-back guard structurally unable to verify any
                // target whose meta chain crosses a cache-off dep (e.g. a
                // toolchain reached through `//@heph/bin:*` — hostbin is
                // cache-off), failing `r lint //...` on already-linted trees.
                Some(
                    self.acquire_with_notice(
                        &rs,
                        addr,
                        Some(hashin),
                        self.announce_if_blocked(
                            &rs,
                            addr,
                            self.result_lock().write(addr, hashin, ctoken),
                        ),
                    )
                    .await?,
                )
            };
            let executed = Arc::new(
                self.clone()
                    .execute_and_cache_inner(rs.clone(), opts)
                    .await?,
            );
            let (guard, handed) = match write {
                Some(write) if durable => {
                    // Same gap-free hand-off as the miss path below.
                    let up = write
                        .downgrade(ctoken)
                        .await
                        .with_context(|| format!("downgrading result lock for {addr}"))?;
                    let read = self.result_lock().read(addr, hashin, ctoken).await?;
                    drop(up);
                    let (slot, read) = GuardSlot::new(
                        addr,
                        hashin,
                        Resolved::Executed(Arc::clone(&executed)),
                        read,
                    );
                    (Some(slot), Some(read))
                }
                _ => (None, None),
            };
            return Ok((
                Arc::new(LockedResolution {
                    guard,
                    executed: Some(executed),
                    manifest: None,
                    manifest_meta: None,
                    remote: known_remote(None),
                    hit: None,
                    rebuilt: Default::default(),
                }),
                handed,
            ));
        }

        // 1. Optimistically take a plain shared read lock and probe the cache at
        //    the manifest level (see the doc comment). The read rides with every
        //    caller's artifacts, protecting the entry while in use.
        let read = self
            .acquire_with_notice(
                &rs,
                addr,
                Some(hashin),
                self.announce_if_blocked(&rs, addr, self.result_lock().read(addr, hashin, ctoken)),
            )
            .await?;
        // A stale entry falls through as a miss: a hash-only request answers
        // "unknown" below, running nothing and leaving the entry alone (I3),
        // and anything else re-probes under the write lock and rebuilds.
        let max_age = def.target.cache.max_age_local;
        if let Probe::Live(manifest) = self
            .probe_cache_manifest(&rs, addr, hashin, max_age)
            .await?
        {
            // A. Hit — share this read; each caller reads its own outputs under
            // it and offers the codegen write-back / fixpoint in
            // `execute_and_cache` (once per addr, under this riding read). The
            // parsed manifest rides along so callers skip a second read+parse.
            // Where its blobs live is left unresolved: a caller that needs bytes
            // and hasn't got them forces the cell, and one that only needs
            // hashouts never does.
            return Ok(self.local_hit(&rs, addr, hashin, manifest, read).await);
        }

        // B. Miss: a plain read cannot upgrade. Drop it and take the exclusive
        //    write lock directly — after a miss we'll almost certainly execute,
        //    so this skips the upgradable→upgrade two-step. It also serializes
        //    the execute phase per addr, replacing the old exclusive result lock.
        //
        //    Unless this is a hash-only request. Then the write acquire below
        //    would contend a riding read held by the very request we are nested
        //    inside, which cannot release it until we return. Answer "unknown"
        //    and let the caller decide — that is a deadlock, not contention.
        if rs.hash_only() {
            return Err(HashUnknownError { addr: addr.clone() }.into());
        }
        drop(read);
        // Before the write lock (D18): the first fetch of a credentialed
        // remote cache, for a target that would look in it or write to it.
        // The non-cacheable path above never gets here, so it never fetches
        // a cache's credential; a failed fetch disables the cache, never the
        // target (I12).
        self.bootstrap_cache_credentials(
            &rs,
            addr,
            def.target.cache.remote()
                && (self.remote_caches.has_readable() || self.remote_caches.has_writable()),
        )
        .await;
        // The write lock, without queueing behind readers of a revision that
        // has become a hit since the probe. A blocking `write` waits for every
        // reader to drain, and a reader may be a long-running consumer riding
        // the entry a concurrent builder just produced — an entrypoint's tool
        // holds its closure's reads for its whole run — so a miss that lost
        // the race to build would wait for that consumer to exit rather than
        // share the result (N10). Instead: try; when taken, wait for the
        // target's gateway (free once any build of it is done), re-probe
        // under a read, and share a hit; a miss still contended was a passing
        // prober's read (or the winner failed), so try again, backing off.
        //
        // The whole contended wait is one notice, whichever arm it is in —
        // the gateway, the read, or the backoff — so a target held by another
        // process or request is announced once after `RESULT_LOCK_NOTICE`,
        // with the holder where it is known, and cleared when the wait ends.
        let write = match self
            .result_lock()
            .try_write(addr, hashin)
            .with_context(|| format!("acquiring result lock for {addr}"))?
        {
            Some(write) => write,
            None => {
                let (engine, rs_ref) = (&*self, &rs);
                let contended = contend_for_write(
                    || engine.result_lock().try_write(addr, hashin),
                    || engine.result_lock().lock_target(addr, ctoken),
                    // A probe failure ends the wait as a "hit" carrying the
                    // error, so it surfaces with its own context rather than
                    // under the lock-acquire one the notice wrapper adds.
                    || async move {
                        let read = engine.result_lock().read(addr, hashin, ctoken).await?;
                        Ok(
                            match engine
                                .probe_cache_manifest(rs_ref, addr, hashin, max_age)
                                .await
                                .with_context(|| format!("probing the local cache for {addr}"))
                            {
                                Ok(Probe::Live(manifest)) => Some(Ok((manifest, read))),
                                // Stale: still a miss, so keep contending; the
                                // winner's re-check rebuilds it.
                                Ok(Probe::Absent | Probe::Stale { .. }) => None,
                                Err(e) => Some(Err(e)),
                            },
                        )
                    },
                    ctoken,
                );
                // The whole wait, whichever arm it is in: `try_write` above
                // found the lock taken.
                let contended = self.announce_if_blocked(&rs, addr, contended);
                match self
                    .acquire_with_notice(&rs, addr, Some(hashin), contended)
                    .await?
                {
                    Contended::Won(write) => write,
                    Contended::Hit(Err(e)) => return Err(e),
                    Contended::Hit(Ok((manifest, read))) => {
                        // Branch A, reached late.
                        return Ok(self.local_hit(&rs, addr, hashin, manifest, read).await);
                    }
                }
            }
        };

        // Re-check (manifest level) under the write lock: covers the drop window
        // above and any writer that produced the artifacts while we waited. The
        // write lock excludes all others, so one re-check suffices. On the rare
        // race-win we share without executing; otherwise we execute + cache the
        // full set, which `build_eresult` filters per caller.
        let (executed, manifest, remote, hit) = match self
            .probe_cache_manifest(&rs, addr, hashin, max_age)
            .await?
        {
            // Same as branch A: where the blobs live stays unresolved until a
            // caller needs them.
            Probe::Live(manifest) => (
                None,
                Some(manifest),
                RemoteCell::new(),
                (!rs.hash_only()).then_some(hcore::events::CacheHitKind::Local),
            ),
            probe @ (Probe::Absent | Probe::Stale { .. }) => {
                // A stale entry (I5) is a miss with a reason. Its manifest
                // is deleted here, under this write lock and before the
                // re-run: a re-run cut short (cancelled, or a write error)
                // after committing some of its blobs would otherwise
                // leave the old manifest naming the new bytes under the
                // old `hashout`s, and live again once the path is back.
                // Deleted, the entry is absent until a re-run commits a
                // whole one. The manifest stays in memory for
                // `report_stale_rebuild`. An expired one (D27) goes the
                // same way, so a re-run cut short leaves nothing that
                // names its bytes under the old `hashout`s.
                let stale = match probe {
                    Probe::Stale { reason, manifest } => {
                        self.delete_stale_manifest(addr, hashin, &reason).await?;
                        Some((reason, manifest))
                    }
                    _ => None,
                };
                // The settled local miss: both probes came back empty under the
                // write lock, so this fires exactly once per cold target — the
                // probe itself stays silent on a miss (see
                // `probe_cache_manifest`). Uncacheable targets never reach this
                // path (early return above), so the hit/miss stats cover only
                // targets that could have hit. A hash-only request returned
                // before the write lock, so none of the events below is one.
                //
                // Formatted once for every event this branch emits.
                let addr_s = addr.format();
                rs.emit(crate::engine::event::BuildEventKind::LocalCacheMiss {
                    addr: addr_s.clone(),
                });
                // Local miss under the write lock: ask the remote caches whether
                // this revision exists. A dependent that just needs this target's
                // `hashout` must not pay for its outputs, so no output blob is
                // downloaded here unless the caller is about to read all of them
                // and they are small (see `probe_remote_revision`). The
                // manifest is mirrored into the local cache (safe under the write
                // lock, which excludes GC and other writers) and each caller pulls
                // the groups it reads in `execute_and_cache`.
                //
                // Bracket the pull with one `RemoteCacheRead` span per target
                // (only when a readable cache exists) so a slow download shows as
                // a single `↓` op in the per-target timeline — never one per
                // blob/cache.
                // Honor the target's `remote_enabled`: drivers whose output
                // embeds host-local paths (e.g. the nix driver bakes absolute
                // `/nix/store/...` wrapper paths) set it false so a wrapper built
                // on one machine is never pulled onto another that lacks that
                // store path — which would `exec` a missing path (status 127).
                // `remote()` is also false for a `max_age_local` target
                // (D17): the remote keeps no write time.
                //
                // After a stale miss the remote is skipped for this run
                // (I6): what it holds names no host path, so it is either
                // a revision built on another machine or the same stale
                // output, and neither is checked here.
                let remote_attempted = stale.is_none()
                    && def.target.cache.remote()
                    && self.remote_caches.has_readable();
                let located = if remote_attempted {
                    let span_addr = addr_s.clone();
                    // Every blob a caller of this addr could read must still be on
                    // the remote for the hit to stand (see `probe_remote_revision`).
                    let needed: Vec<String> = def.target.output_names();
                    // A backend read error is not an error here: the remote
                    // set reports it as absence (breaker), so the target is a
                    // plain `Miss`. Only a local error the probe propagates
                    // (storing a blob, mirroring the manifest) or a
                    // cancellation returns here, before any outcome: the
                    // resolution failed, nothing was settled.
                    crate::engine::event::emit_scope(
                        &rs,
                        crate::engine::event::BuildEventKind::RemoteCacheReadStart {
                            addr: addr_s.clone(),
                        },
                        move |error| crate::engine::event::BuildEventKind::RemoteCacheReadEnd {
                            addr: span_addr,
                            error: error.map(crate::engine::event::ErrorDetail::into_message),
                        },
                        self.probe_remote_revision(
                            ctoken,
                            addr,
                            opts.hashin.as_str(),
                            &needed,
                            reads,
                        ),
                    )
                    .await?
                } else {
                    None
                };
                match located {
                    Some((manifest, rev)) => {
                        // A revision located on the remote is a cache hit —
                        // "already built elsewhere", execution skipped. Emit it so
                        // the cached count (TUI, GHA, telemetry) reflects remote
                        // hits, not just local ones.
                        rs.emit(crate::engine::event::BuildEventKind::RemoteCacheHit {
                            addr: addr_s.clone(),
                            cache: self.remote_caches.cache_name(&rev).map(str::to_owned),
                        });
                        rs.emit(crate::engine::event::BuildEventKind::CacheOutcome {
                            addr: addr_s,
                            outcome: hcore::events::CacheOutcomeKind::RemoteHit,
                            reason: None,
                            stale_host_path: None,
                        });
                        // The one place the answer is already in hand: this cell
                        // just located the revision, so the lazy cell starts
                        // resolved and no caller re-fetches the manifest.
                        (
                            None,
                            Some(Arc::new(manifest)),
                            known_remote(Some(Arc::new(rev))),
                            (!rs.hash_only()).then_some(hcore::events::CacheHitKind::Remote),
                        )
                    }
                    None => {
                        // Only a real remote lookup that came back empty is a
                        // remote miss; skip the event when no readable remote was
                        // consulted at all.
                        if remote_attempted {
                            rs.emit(crate::engine::event::BuildEventKind::RemoteCacheMiss {
                                addr: addr_s.clone(),
                            });
                        }
                        // The target's outcome, remote or not, and before the
                        // build: a build that then fails still had to build.
                        rs.emit(crate::engine::event::BuildEventKind::CacheOutcome {
                            addr: addr_s.clone(),
                            outcome: hcore::events::CacheOutcomeKind::Miss,
                            reason: stale.as_ref().map(|(reason, _)| reason.message()),
                            stale_host_path: stale
                                .as_ref()
                                .and_then(|(reason, _)| reason.host_path())
                                .map(str::to_owned),
                        });
                        let executed = self
                            .clone()
                            .execute_and_cache_inner(rs.clone(), opts)
                            .await?;
                        // An expired entry's re-run is expected to differ
                        // now and then (live state); only a gone host
                        // path's is reported (I5).
                        if let Some((StaleReason::HostPathGone { path }, old)) = &stale {
                            report_stale_rebuild(&rs, addr_s, path, old, &executed.meta);
                        }
                        (Some(Arc::new(executed)), None, known_remote(None), None)
                    }
                }
            }
        };

        // A hit after all (the re-check, or the remote): the last failure is
        // stale. Under the write lock. An execute cleared it itself.
        if executed.is_none() {
            rs.clear_failure(&self.failure_slots, addr).await;
        }

        // Downgrade to an upgradable read, then take a plain read while still
        // holding the gateway (gap-free — no writer can delete what we just
        // confirmed/wrote), and release the gateway. The plain read rides with
        // the artifacts.
        let up = write
            .downgrade(ctoken)
            .await
            .with_context(|| format!("downgrading result lock for {addr}"))?;
        let read = self.result_lock().read(addr, hashin, ctoken).await?;
        drop(up);
        // Exactly one of the two is `Some`: the re-check hit, the remote hit,
        // or this cell executed.
        let resolved = match (&executed, &manifest) {
            (Some(ex), _) => Resolved::Executed(Arc::clone(ex)),
            (None, Some(m)) => Resolved::Hit(Arc::clone(m)),
            (None, None) => anyhow::bail!("{addr}: resolved with neither a manifest nor outputs"),
        };
        let (slot, read) = GuardSlot::new(addr, hashin, resolved, read);
        Ok((
            Arc::new(LockedResolution {
                guard: Some(slot),
                executed,
                manifest_meta: manifest.as_deref().map(Manifest::artifacts_meta),
                manifest,
                remote,
                hit,
                rebuilt: Default::default(),
            }),
            Some(read),
        ))
    }

    /// Reconcile a codegen target's outputs with the tree, however the target was
    /// reached.
    ///
    /// A codegen target's contract is about the *tree*, not about the invocation:
    /// `copy` says "this generated file lives here, and the provenance xattr keeps
    /// `glob()` off it", `in_place` says "these committed files are the transform's
    /// output". Neither claim is weaker because the run reached the target through
    /// a dependent or a group instead of naming it — that only changes what the
    /// user typed, not what the graph says the tree should hold. So this runs on
    /// every frame that resolves the target: the top-level one, a dependent, and
    /// the `meta` walk that only hashes it (the whole of a fully-cached build).
    ///
    /// Single-flighted per addr per request, so the tree is written once however
    /// many frames offer it — and so the guard below and the fixpoint registration,
    /// which belong with the write, run once too.
    ///
    /// Skipped on a hash-only request: those are nested inside a live resolution
    /// (the write-back guard, the fixpoint recompute) and must not touch the tree.
    /// A frozen run does not write but still runs — that is where it diffs.
    async fn materialize_codegen(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        opts: &ExecuteOptions<'_>,
        locked: &Arc<LockedResolution>,
        cached: &[ResultArtifact],
    ) -> anyhow::Result<()> {
        if rs.hash_only() || rs.ctoken().is_cancelled() {
            return Ok(());
        }
        if !has_codegen_output(&opts.def.target.outputs) {
            return Ok(());
        }

        // force/shell never cache, so they never register a fixpoint.
        let can_cache =
            !opts.force && !opts.no_scratch && opts.def.target.cache.enabled && !opts.shell;
        let engine = Arc::clone(self);
        let def = Arc::clone(opts.def);
        let hashin = opts.hashin.clone();
        let cached = cached.to_vec();
        rs.data
            .mem_codegen_tree
            .once(
                AddrKey(opts.def.target.addr.clone()),
                enclose!((rs, locked) move || async move {
                    engine
                        .materialize_codegen_inner(rs, &def, &hashin, &locked, cached, can_cache)
                        .await
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }

    /// The body of [`Self::materialize_codegen`], run once per addr per request.
    async fn materialize_codegen_inner(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        def: &LinkedTargetDef,
        hashin: &str,
        locked: &LockedResolution,
        mut cached: Vec<ResultArtifact>,
        can_cache: bool,
    ) -> anyhow::Result<()> {
        let frozen = rs.frozen();
        let groups = codegen_groups(def);

        // The calling frame's artifacts cover the codegen groups when it executed
        // the target (that hands back the full output set) or asked for them
        // itself. Otherwise fetch exactly what is missing: a dependent reads one
        // group and the `meta` walk reads none at all — neither is a reason to
        // leave the rest of the target's files unreconciled.
        let missing: Vec<String> = groups
            .iter()
            .filter(|g| {
                !cached
                    .iter()
                    .any(|a| a.r#type == ManifestArtifactType::Output && &a.group == *g)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            match self
                .fetch_output_artifacts(&rs, def, hashin, locked, &missing)
                .await?
            {
                Some(arts) => cached.extend(arts),
                // The revision is cached but its bytes are gone (evicted remote,
                // failed transfer). The frame that actually reads those outputs
                // rebuilds — see the `unavailable` branch of `execute_and_cache` —
                // and this write-back rides the next resolution. Nothing to write
                // is not a reason to fail a build that asked for something else.
                None => {
                    tracing::debug!(
                        addr = %def.target.addr,
                        groups = ?missing,
                        "codegen write-back skipped: outputs unavailable",
                    );
                    return Ok(());
                }
            }
        }

        // Guard the write against a tree that moved under us — an in_place target
        // is about to overwrite the very files it hashed as inputs. It lives here,
        // inside the single flight, because it exists to protect this write: one
        // write, one guard, whichever frame got here first.
        if !frozen {
            Arc::clone(&self)
                .check_in_place_inputs_unchanged(&rs, def)
                .await?;
        }

        self.open_codegen_index(&rs).await?;
        let written = if frozen {
            let (target, root) = (Arc::clone(&def.target), self.cfg.root.clone());
            let index = Arc::clone(&self.codegen_index);
            hcore::blocking::run(move || {
                // The frozen check writes and records nothing and takes no
                // lock; its snapshot only steers the `in_place` guard.
                let snap = index.snapshot()?;
                Self::materialize_codegen_tree(
                    &target,
                    &cached,
                    &root,
                    &CodegenWrite {
                        frozen: true,
                        copy_writes: None,
                        snapshot: Some(&snap),
                    },
                )
            })
            .await?
        } else {
            self.codegen_write_back(&rs, def, cached).await?
        };

        // Test-only seam: an edit landing here reaches the fixpoint recompute
        // below but not the revision it would file. See
        // `Engine::set_codegen_written_hook`.
        #[cfg(any(test, feature = "test-support"))]
        if !frozen && let Some(hook) = &self.codegen_written_hook {
            hook(&def.target.addr);
        }

        // Fixpoint registration: idempotent, and a no-op unless this is an in_place
        // target whose tree just moved — when the write-back moved nothing, the
        // guard above already established that the tree hashes to `hashin`, so the
        // fixpoint would recompute that same key and early-return. Skipping it
        // there saves a full input re-hash on the steady-state path (an
        // already-formatted tree), which is the common case.
        if !frozen && can_cache && !written.is_empty() {
            self.maybe_store_fixpoint(&rs, def, hashin, &written)
                .await?;
        }
        Ok(())
    }

    /// A non-frozen write-back, under the codegen index's write protocol
    /// (spec: Write protocol; J2, J5, J9).
    ///
    /// 1. One blocking job, no lock: the [`Landing`](hwalk::codegen_index::Landing)
    ///    of every `copy` entry (unchanged ones included) against a snapshot.
    ///    Nothing to do — a warm run — returns here: no lock, no commit, no
    ///    file. A target with `in_place` groups still runs the byte mover for
    ///    them, its `copy` entries untouched.
    /// 2. With no db yet, the import lock (async, cancellable) and
    ///    `create_db` under it, released before the target lock.
    /// 3. The target's codegen lock (async, cancellable: no blocking permit
    ///    held while waiting); its guard moves into a second blocking job that
    ///    marks the rows pending, moves only the selected bytes, and settles.
    ///    A failed settle fails the write-back.
    async fn codegen_write_back(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        cached: Vec<ResultArtifact>,
    ) -> anyhow::Result<WrittenPaths> {
        let target = Arc::clone(&def.target);
        let (has_copy, has_in_place) = codegen_modes(&target);
        let root = self.cfg.root.clone();
        let index = Arc::clone(&self.codegen_index);
        let addr = target.addr.format();
        let cached = Arc::new(cached);

        // Step 1: compare, no lock.
        let plan = if has_copy {
            hcore::blocking::run(enclose!((target, cached, root, index, addr) move || {
                let landings = codegen_landings(&target, &cached, &root)?;
                index.snapshot()?.needs_write_back(&addr, &landings)
            }))
            .await
            .with_context(|| format!("comparing {addr}'s codegen outputs with the index"))?
        } else {
            None
        };

        let Some(plan) = plan else {
            if !has_in_place {
                return Ok(WrittenPaths::default());
            }
            return self.write_in_place_only(target, cached).await;
        };

        if index.store().is_none() {
            let import = self.codegen_locks.import(rs.ctoken()).await?;
            let idx = Arc::clone(&index);
            // The guard moves into the job and is released when it ends,
            // before the target lock is taken (J9).
            hcore::blocking::run(move || idx.create_db(&import).map(drop))
                .await
                .context("creating the codegen index")?;
        }
        let guard = self.codegen_locks.target(&addr, rs.ctoken()).await?;

        let outcome = hcore::blocking::run(enclose!((addr) move || -> anyhow::Result<_> {
            let mut wb = index.begin_write_back(guard, plan)?;
            let snap = index.snapshot()?;
            let section = snap.section();
            let writes: rustc_hash::FxHashSet<Vec<u8>> =
                wb.writes().map(|l| l.path.clone()).collect();
            let outside_section = if section.is_present() {
                wb.writes()
                    .filter(|l| !section.match_point(&l.path, false).is_territory())
                    .count()
            } else {
                0
            };
            let no_section_hint =
                !writes.is_empty() && !section.is_present() && !index.no_section_hint_shown()?;
            if no_section_hint {
                wb.mark_no_section_hint_shown();
            }
            let written = Self::materialize_codegen_tree(
                &target,
                &cached,
                &root,
                &CodegenWrite {
                    frozen: false,
                    copy_writes: Some(&writes),
                    snapshot: Some(&snap),
                },
            )?;
            let outputs = CopyOutputs::of(&target)?;
            let report = wb
                .settle_with(&|p| outputs.contains(p), &|d| outputs.below_root(d))
                .with_context(|| format!("recording {addr}'s codegen write-back"))?;
            Ok((written, report, outside_section, no_section_hint))
        }))
        .await?;
        let (written, report, outside_section, no_section_hint) = outcome;
        // Recording the flag twice is harmless; printing it twice is not.
        let no_section_hint = no_section_hint
            && !self
                .codegen_no_section_hint_printed
                .swap(true, std::sync::atomic::Ordering::Relaxed);

        for path in &report.overwritten_edits {
            let path = String::from_utf8_lossy(path);
            tracing::warn!(
                addr = %addr,
                path = %path,
                "overwrote hand edits to {path}; the previous content is gone"
            );
        }
        for path in &report.deleted {
            tracing::debug!(addr = %addr, path = %String::from_utf8_lossy(path), "deleted a codegen output the target no longer produces");
        }
        for path in &report.dropped {
            tracing::debug!(addr = %addr, path = %String::from_utf8_lossy(path), "kept a codegen file the target no longer produces");
        }
        for dir in &report.removed_dirs {
            tracing::debug!(addr = %addr, dir = %String::from_utf8_lossy(dir), "removed a directory the deleted codegen outputs left empty");
        }
        for msg in write_back_hints(&addr, outside_section, no_section_hint) {
            tracing::warn!(addr = %addr, files = outside_section, "{msg}");
        }
        Ok(written)
    }

    /// The byte mover for a write-back that records nothing in the codegen
    /// index: every `copy` entry is left alone, and the `in_place` guard
    /// ([`in_place_skips`]) reads a fresh snapshot, so a path another target
    /// recorded is left to its owner and one recorded for this target is
    /// refused. `in_place` files are sources, not generated files, so the
    /// index has nothing to record for them (docs/CODEGEN.md). Shared by a
    /// passing write-back with no `copy` entry to write and by the write-back
    /// of a failed run, so the two cannot drift.
    async fn write_in_place_only(
        &self,
        target: Arc<crate::engine::driver::targetdef::TargetDef>,
        cached: Arc<Vec<ResultArtifact>>,
    ) -> anyhow::Result<WrittenPaths> {
        let root = self.cfg.root.clone();
        let index = Arc::clone(&self.codegen_index);
        hcore::blocking::run(move || {
            let none = rustc_hash::FxHashSet::default();
            let snap = index.snapshot()?;
            Self::materialize_codegen_tree(
                &target,
                &cached,
                &root,
                &CodegenWrite {
                    frozen: false,
                    copy_writes: Some(&none),
                    snapshot: Some(&snap),
                },
            )
        })
        .await
    }

    /// Write a failed `in_place` run's fixes back over the tree (D12, D15,
    /// D16), from the [`FailureWriteBack`] the managed layer attached to `err`.
    /// The target still fails (D3): this only decides what reaches the tree,
    /// and reports it for the failure box.
    ///
    /// The engine's half of the D16 predicate, re-checked here because the
    /// managed layer cannot see `--frozen` and is not to be trusted with the
    /// tree: a target with a `write_on_failure` path, a process exit behind
    /// `err`, not `--shell`, not hash-only, not cancelled, not timed out (a
    /// timeout stops the run as a signal does, and may cut a fixer off
    /// mid-write, whatever exit the process reports after). Then:
    /// `--frozen`, a signal, or an exit code of 128 and above write nothing
    /// and say why; an exit code from 1 to 127 writes.
    ///
    /// Entered through the **same** `mem_codegen_tree` cell as a passing
    /// write-back, so one addr is written once per request whichever frame
    /// gets there first — the "unavailable, rebuild" branch of
    /// `execute_and_cache` included: when a passing frame already wrote, this
    /// writes nothing and reports nothing. Inside, the same moved-source guard
    /// ([`Self::check_in_place_inputs_unchanged`]) runs first; then the same
    /// byte mover as a passing `in_place` write-back
    /// ([`Self::write_in_place_only`]) over the run's tars, whose guard reads
    /// the codegen index. No cache write, no fixpoint and no index record: a
    /// failed run recorded no revision (E1), and an `in_place` file is a
    /// source, which the index never records.
    ///
    /// Called from `execute`'s failure arm, after the sandbox was left for
    /// diagnostics (which keeps the directory, so the tars are still there)
    /// and before the slot is filled, which lists what was written in
    /// `fixes.txt`.
    ///
    /// Never fails: a guard refusal — a source that really moved — is
    /// [`FixesNotWritten::MovedSource`] plus the guard's message in
    /// [`WriteBackOnFailure::error`], which the caller joins to the tool's
    /// error (I5); a write error, or a guard that could not run, is a `warn!`,
    /// [`FixesNotWritten::WriteFailed`] and the same error line (I7, U37).
    ///
    /// [`FailureWriteBack`]: hplugin::error::FailureWriteBack
    /// [`FixesNotWritten::MovedSource`]: hplugin::error::FixesNotWritten::MovedSource
    /// [`FixesNotWritten::WriteFailed`]: hplugin::error::FixesNotWritten::WriteFailed
    pub(crate) async fn materialize_codegen_on_failure(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        shell: bool,
        err: &anyhow::Error,
    ) -> WriteBackOnFailure {
        use hplugin::error::{FailureFixes, FixesNotWritten};

        if shell
            || rs.hash_only()
            || rs.ctoken().is_cancelled()
            || hplugin::error::is_cancelled(err)
            || crate::engine::run_timeout::is_timed_out(err)
            || !hdriver_support::failure_out::target_writes_back_on_failure(&def.target)
        {
            return WriteBackOnFailure::default();
        }
        let Some(exit) = hplugin::error::process_exit(err).filter(|e| e.is_failure_status()) else {
            return WriteBackOnFailure::default();
        };
        let not_written = |why| WriteBackOnFailure {
            fixes: Some(FailureFixes::NotWritten(why)),
            error: None,
        };
        if rs.frozen() {
            return not_written(FixesNotWritten::Frozen);
        }
        match exit {
            hplugin::error::Exit::Signal(sig) => return not_written(FixesNotWritten::Signal(sig)),
            hplugin::error::Exit::Code(code)
                if !hdriver_support::failure_out::write_back_exit(exit) =>
            {
                return not_written(FixesNotWritten::HighExit(code));
            }
            hplugin::error::Exit::Code(_) => {}
        }
        // Nothing collected (every declared path missing, or a driver that
        // keeps no fixes): nothing to write, nothing to report. Unless the
        // managed layer's collect failed (I7): its error already carries
        // why, and the fixes say none were written (U43) — when no frame of
        // this addr wrote the tree this request already, which the cell
        // says, as it does below (HERM).
        let Some(write_back) = hplugin::error::failure_write_back(err) else {
            if hcore::hmemoizer::downcast_chain_ref::<hplugin::error::FixesNotWrittenWhy>(err)
                .is_some()
                && rs
                    .data
                    .mem_codegen_tree
                    .peek(&AddrKey(def.target.addr.clone()))
                    .is_none()
            {
                return not_written(FixesNotWritten::WriteFailed);
            }
            return WriteBackOnFailure::default();
        };
        let cached: Vec<ResultArtifact> = write_back
            .0
            .iter()
            .cloned()
            .map(ResultArtifact::from_run)
            .collect();

        // Set by this frame's closure, when it is the one that ran.
        let ran: Arc<std::sync::OnceLock<FailureWriteBackRan>> = Arc::default();
        let engine = Arc::clone(self);
        let def_owned = def.clone();
        let entered = rs
            .data
            .mem_codegen_tree
            .once(
                AddrKey(def.target.addr.clone()),
                enclose!((rs, ran) move || async move {
                    let outcome = match Arc::clone(&engine)
                        .check_in_place_inputs_unchanged(&rs, &def_owned)
                        .await
                    {
                        Err(e) => FailureWriteBackRan::from_guard(e),
                        Ok(()) => {
                            let written = match engine.open_codegen_index(&rs).await {
                                Ok(()) => {
                                    engine
                                        .write_in_place_only(
                                            Arc::clone(&def_owned.target),
                                            Arc::new(cached),
                                        )
                                        .await
                                }
                                Err(e) => Err(e),
                            };
                            match written {
                                Ok(written) => FailureWriteBackRan::Written(written),
                                Err(e) => FailureWriteBackRan::Failed(e),
                            }
                        }
                    };
                    // The cell runs this closure at most once.
                    drop(ran.set(outcome));
                    // Never an error in the cell: what a failed run's
                    // write-back hit is reported on its own failure, not
                    // replayed to a later frame of the same addr.
                    Ok(())
                }),
            )
            .await;
        if let Err(e) = entered {
            let e = unwrap_arc_err(e);
            log_write_back_failed(&def.target.addr, &e, &rs.scrub_for(&[&def.target.addr]));
            return WriteBackOnFailure::write_failed(&e);
        }
        match ran.get() {
            // A passing frame of this addr already wrote the tree this request.
            None => WriteBackOnFailure::default(),
            Some(ran) => ran.report(
                &def.target.addr,
                self.root(),
                &rs.scrub_for(&[&def.target.addr]),
            ),
        }
    }

    /// Read `outputs` of an already-resolved revision out of the cache, pulling
    /// any blob that is not local yet. `None` when a needed blob is neither local
    /// nor obtainable.
    ///
    /// The same read the cache-hit branch of [`execute_and_cache`] performs, for a
    /// caller that needs output groups it did not itself request.
    ///
    /// [`execute_and_cache`]: Self::execute_and_cache
    async fn fetch_output_artifacts(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        hashin: &str,
        locked: &LockedResolution,
        outputs: &[String],
    ) -> anyhow::Result<Option<Vec<ResultArtifact>>> {
        // No manifest means this resolution executed (a settled miss, or an
        // uncacheable force/shell run), and an execute hands back the *full* output
        // set — so a caller that got here with something missing cannot exist, and
        // there is nothing to read a manifest for.
        let Some(manifest) = locked.manifest.as_deref() else {
            return Ok(None);
        };
        let Some(residency) = self
            .materialize_blobs(rs, manifest, &locked.remote, def, hashin, outputs)
            .await?
        else {
            return Ok(None);
        };
        let Some(arts) = self
            .artifacts_from_manifest(
                rs.ctoken(),
                &def.target.addr,
                hashin,
                manifest,
                outputs,
                residency,
            )
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            arts.into_iter().map(ResultArtifact::from_cache).collect(),
        ))
    }

    /// The byte-moving half of [`Self::materialize_codegen`]. For each codegen
    /// output group:
    /// - `frozen`: build a unified diff between the generated bytes and the tree
    ///   file, accumulate per-file diffs, and on any divergence return a
    ///   [`FrozenCheckError`] without writing anything.
    /// - otherwise: unpack the cached artifact into the workspace root (copy
    ///   semantics). `Copy` (net-new) groups additionally stamp every written file
    ///   with the codegen xattr so a later fs glob excludes them; `InPlace` groups
    ///   are not stamped (they overwrite tracked source files).
    ///
    /// This walks every generated file, reads its bytes out of the cache, reads the
    /// tree file back and (when frozen) diffs the two — the heaviest synchronous
    /// read on the result path, and one that parks on any queued sqlite write to
    /// the artifact it is walking. It does not belong on a runtime worker, so it is
    /// synchronous and called only through `hcore::blocking::run`.
    ///
    /// A pool job outliving a cancelled caller is the accepted cost: a run
    /// cancelled mid write-back reports cancelled while the job finishes rewriting
    /// the tree. Stopping half way would be worse — the write-back is per-file and
    /// the tree is the user's source, so an abandoned job leaves a *partial*
    /// codegen tree either way, and letting it finish at least leaves a consistent
    /// one.
    fn materialize_codegen_tree(
        target: &crate::engine::driver::targetdef::TargetDef,
        cached: &[ResultArtifact],
        root: &std::path::Path,
        w: &CodegenWrite<'_>,
    ) -> anyhow::Result<WrittenPaths> {
        use crate::engine::driver::targetdef::path::CodegenMode;
        let frozen = w.frozen;
        let addr = target.addr.format();

        // The root-relative paths this call actually moved, each with the
        // content hashout (`hwalk::bytes_hashout`) it now holds. Content
        // writes, exec-bit reconciles and symlink recreates all count; the
        // codegen xattr does not (it is metadata, outside the `@heph/fs`
        // content+exec-bit hash). Empty therefore means the tree still hashes
        // exactly as it did before this call — which is what lets the caller
        // skip the fixpoint recompute — and the fixpoint check uses the map
        // itself: these are the only paths whose bytes may differ between what
        // the run read and what the recompute reads, and only to these hashes.
        //
        // The hash is computed from the bytes in memory, never re-read from
        // disk: a re-read could see an edit that landed after the write, which
        // is exactly what the check must catch. A recreated symlink maps to
        // `None` — the fs walker follows links, and the write-back does not
        // know the bytes behind one — so a written symlink refuses the fixpoint.
        let mut written = WrittenPaths::default();
        let mut frozen_diff = hcore::failure::FrozenDiff::default();

        // Map each codegen output group to its declared mode (first non-None
        // path wins). One group can back MULTIPLE cached Output artifacts (e.g.
        // several `out` entries sharing a group), so the loop below is driven off
        // the cached artifacts and looks the mode up per artifact — covering every
        // artifact, and exactly once.
        let group_mode = codegen_group_modes(target);

        for artifact in cached {
            if artifact.r#type != ManifestArtifactType::Output {
                continue;
            }
            let Some(mode) = group_mode.get(artifact.group.as_str()).copied() else {
                continue;
            };
            let group = artifact.group.as_str();

            if frozen {
                // Compare each generated file against the tree; never write.
                let walker = artifact
                    .content
                    .walk()
                    .with_context(|| format!("walk codegen output for frozen check: {group}"))?;
                for entry in walker {
                    let entry = entry
                        .with_context(|| format!("read codegen entry for frozen check: {group}"))?;
                    let (new_bytes, x) = match entry.kind {
                        WalkEntryKind::File { mut data, x, .. } => {
                            let mut buf = Vec::new();
                            std::io::Read::read_to_end(&mut data, &mut buf)
                                .with_context(|| format!("read generated file {:?}", entry.path))?;
                            (buf, x)
                        }
                        WalkEntryKind::Symlink { .. } => continue,
                    };
                    let tree_path = root.join(&entry.path);
                    // Symmetric with the write-back guard below: an `in_place`
                    // target never touches a copy-owned tree file, so a
                    // divergence there is not drift this target would reconcile —
                    // don't flag it in the frozen check.
                    if matches!(mode, CodegenMode::InPlace { .. })
                        && in_place_skips(w.snapshot, &addr, &codegen_rel(root, &entry.path)?)?
                    {
                        continue;
                    }
                    let old_bytes = match std::fs::read(&tree_path) {
                        Ok(b) => b,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!("read tree file {:?} for frozen check", tree_path)
                            });
                        }
                    };
                    let content_same = old_bytes == new_bytes;
                    // The exec bit is part of the (content + exec-bit) fs hash, so
                    // a mode-only divergence is real drift the non-frozen run
                    // would write back — flag it here too, symmetric with the
                    // write-back reconcile.
                    #[cfg(unix)]
                    let exec_same = {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::metadata(&tree_path)
                            .map(|m| (m.permissions().mode() & 0o111 != 0) == x)
                            .unwrap_or(!x)
                    };
                    #[cfg(not(unix))]
                    let exec_same = {
                        // No exec-bit concept on this platform.
                        let _ = x;
                        true
                    };
                    if content_same && exec_same {
                        continue;
                    }
                    let path_label = entry.path.display().to_string();
                    if !content_same {
                        let old = String::from_utf8_lossy(&old_bytes);
                        let new = String::from_utf8_lossy(&new_bytes);
                        push_unified_diff(&mut frozen_diff, &path_label, &old, &new);
                    }
                    #[cfg(unix)]
                    if !exec_same {
                        let want = if x { "executable" } else { "non-executable" };
                        frozen_diff.push(
                            hcore::failure::DiffOp::Note,
                            format!("mode change: {path_label} should be {want}"),
                        );
                    }
                }
            } else {
                // Materialize the generated tree into the workspace root, but
                // write a file's bytes ONLY when they differ from what's on disk
                // (and reconcile its exec bit separately, below). `@heph/fs`
                // hashes inputs by (content, exec-bit), so re-reading an
                // unchanged file yields the same hash and an idempotent in_place
                // target hits the fixpoint cache instead of re-executing.
                // Skipping identical writes also avoids needless source-control
                // churn and pointless mtime bumps.
                let stamp = target.addr.format();
                let walker = artifact
                    .content
                    .walk()
                    .with_context(|| format!("walk codegen output for write-back: {group}"))?;
                for entry in walker {
                    let WalkEntry { path, kind } = entry
                        .with_context(|| format!("read codegen entry for write-back: {group}"))?;
                    let dest = root.join(&path);
                    // An `in_place` target must not write back into a tree file
                    // that another `codegen = "copy"` target owns (stamped with
                    // the codegen xattr) — doing so would clobber the copy
                    // target's output and leave the provenance pointing at the
                    // wrong producer. Leave such files to their owner.
                    let rel = codegen_rel(root, &path)?;
                    if matches!(mode, CodegenMode::InPlace { .. })
                        && in_place_skips(w.snapshot, &addr, &rel)?
                    {
                        continue;
                    }
                    // A `copy` entry is written only when the write protocol
                    // selected it (step 2); the rest are already recorded.
                    if matches!(mode, CodegenMode::Copy)
                        && w.copy_writes.is_some_and(|s| !s.contains(&rel))
                    {
                        continue;
                    }
                    match kind {
                        WalkEntryKind::File { mut data, x, .. } => {
                            let mut new_bytes = Vec::new();
                            std::io::Read::read_to_end(&mut data, &mut new_bytes)
                                .with_context(|| format!("read generated file {:?}", path))?;
                            // Whether this entry moved the tree: its bytes, its
                            // exec bit, or both. Recorded once, below, with the
                            // hash of the final (bytes, `x`).
                            let mut moved = false;
                            let unchanged =
                                matches!(std::fs::read(&dest), Ok(old) if old == new_bytes);
                            if !unchanged {
                                create_in_dir(&dest, || std::fs::write(&dest, &new_bytes))
                                    .with_context(|| format!("write codegen file {:?}", dest))?;
                                moved = true;
                            }
                            // The exec bit is part of the `@heph/fs` (content,
                            // exec-bit) input hash, so reconcile it to the
                            // generated artifact's `x` even when the bytes are
                            // unchanged — otherwise a target that only flips +x
                            // would never land on disk and the recomputed
                            // fixpoint key would disagree with what ran. Touch
                            // only the exec bits, and only when the boolean
                            // actually differs, so other mode bits stay put and
                            // an already-correct file sees no spurious churn.
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                if let Ok(meta) = std::fs::metadata(&dest) {
                                    let cur = meta.permissions().mode();
                                    if (cur & 0o111 != 0) != x {
                                        let want = if x { cur | 0o111 } else { cur & !0o111 };
                                        std::fs::set_permissions(
                                            &dest,
                                            std::fs::Permissions::from_mode(want),
                                        )
                                        .with_context(
                                            || format!("reconcile exec bit on {:?}", dest),
                                        )?;
                                        moved = true;
                                    }
                                }
                            }
                            // Stamp net-new (Copy) outputs so a later fs glob
                            // excludes them. InPlace outputs overwrite tracked
                            // sources and stay unstamped. (xattr is file metadata,
                            // not content, so it does not perturb the content+x
                            // fs hash.)
                            if matches!(mode, CodegenMode::Copy) {
                                stamp_codegen_xattr(&dest, &stamp)?;
                            }
                            // The artifact's `x` is what the tree should now
                            // carry. Had the reconcile above been skipped (its
                            // metadata read failed), the tree's bit may differ,
                            // the hashes then disagree, and the fixpoint check
                            // refuses — the safe outcome.
                            if moved {
                                written.insert(path, Some(hwalk::bytes_hashout(&new_bytes, x)));
                            }
                        }
                        WalkEntryKind::Symlink { target } => {
                            // Codegen outputs are regular files in practice;
                            // recreate symlinks only when missing or divergent.
                            #[cfg(unix)]
                            {
                                let recreate = match std::fs::read_link(&dest) {
                                    Ok(cur) => cur != target,
                                    Err(_) => true,
                                };
                                if recreate {
                                    create_in_dir(&dest, || {
                                        match std::fs::remove_file(&dest) {
                                            Ok(()) => {}
                                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                            Err(e) => return Err(e),
                                        }
                                        std::os::unix::fs::symlink(&target, &dest)
                                    })
                                    .with_context(|| {
                                        format!("symlink {:?} -> {:?}", dest, target)
                                    })?;
                                    // The bytes behind the link are unknown
                                    // here; `None` refuses the fixpoint.
                                    written.insert(path, None);
                                }
                                // Stamp Copy symlink outputs too, so a later fs
                                // glob excludes them like regular Copy files.
                                if matches!(mode, CodegenMode::Copy) {
                                    stamp_codegen_xattr(&dest, &stamp)?;
                                }
                            }
                        }
                    }
                }
            }
        }

        if frozen && !frozen_diff.is_empty() {
            return Err(anyhow::Error::new(crate::engine::error::FrozenCheckError {
                addr: target.addr.clone(),
                diff: frozen_diff,
            }));
        }

        Ok(written)
    }

    // Memoized by addr:hashin — at most one execute+cache cycle runs per target per request,
    // preventing double-execute when the same target is requested with different output matchers.
    async fn execute_and_cache_inner(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        opts: &ExecuteOptions<'_>,
    ) -> anyhow::Result<ExecutedArtifacts> {
        let addr = opts.def.target.addr.clone();
        let hashin = opts.hashin.clone();
        let spec = Arc::clone(opts.spec);
        let def = Arc::clone(opts.def);
        let use_tmp_cache = !opts.def.target.cache.enabled || opts.shell;
        let interactive = opts.interactive.clone();
        let shell = opts.shell;
        let no_scratch = opts.no_scratch;
        let key = (AddrKey(addr.clone()), hashin.clone());

        rs.data
            .mem_execute_cache
            .once(
                key,
                enclose!((self => engine, rs) move || async move {
                    // Approval gate: an `approval`-required target pauses here for
                    // an explicit user decision (interactive Y/N, stdin prompt, or
                    // `--auto-approve`). Single-flighted by this memoizer cell, so
                    // a target prompts at most once per request. Runs before the
                    // execute semaphore is acquired, so a waiting prompt holds no
                    // worker permit.
                    engine
                        .gate_approval(&rs, &spec, &def)
                        .await
                        .with_context(|| format!("approval {addr}"))?;
                    hcore::hmemoizer::set_phase("execute_cache:engine_execute");
                    // `_execute_guard` is held to the end of this closure, past
                    // `cache_locally`, which reads the outputs out of the sandbox
                    // — and `_live_log` too, since it reads the run's live log,
                    // which is unlinked once the entry holds it.
                    let crate::engine::execute::Executed {
                        artifacts,
                        host_paths,
                        teardown: sandbox_teardown,
                        sandbox_guards,
                        execute_guard: _execute_guard,
                        live_log: _live_log,
                        streamed,
                        credentials: _,
                    } = engine
                        .clone()
                        .execute(
                            rs.clone(),
                            &addr,
                            &spec,
                            &def,
                            &hashin,
                            interactive,
                            crate::engine::execute::ExecuteFlags {
                                shell,
                                no_scratch,
                                outputs_are_material: false,
                                stop: None,
                            },
                        )
                        .await
                        .stage(Boundary::Execute, &addr)?;

                    let checked = match artifacts
                        .iter()
                        .filter(|a| ManifestArtifactType::from(&a.r#type).reaches_dependents())
                        .filter_map(|a| {
                            let hashout = match a.hashout() {
                                Ok(hashout) => hashout,
                                Err(e) => return Some(Err(e)),
                            };
                            ManifestArtifactType::from(&a.r#type)
                                .meta(hashout, a.group.clone())
                                .map(Ok)
                        })
                        .collect::<anyhow::Result<Arc<[_]>>>()
                        .with_context(|| format!("read artifact metas for {addr}"))
                    {
                        // A run that writes no durable entry (caching off, a
                        // shell) has nowhere to keep its host paths: ignored.
                        Ok(metas) if use_tmp_cache => Ok((metas, Vec::new())),
                        // I6 and I8, before anything is written: a refused
                        // list leaves no manifest behind.
                        Ok(metas) => crate::engine::host_paths::checked_for_entry(
                            &addr,
                            def.target.cache.remote(),
                            host_paths,
                        )
                        .await
                        .map(|host_paths| (metas, host_paths)),
                        Err(err) => Err(err),
                    };
                    let (artifacts_meta, host_paths) = match checked {
                        Ok(checked) => checked,
                        Err(err) => {
                            // A target failure, like any `Err` leaving the
                            // execute: nothing reads the sandbox past this
                            // point, so it is removed, its slot guards first
                            // as on the completion path below; under
                            // `--keep-failed-sandboxes` it stays on disk for
                            // a post-mortem of the artifacts it failed to
                            // hash, or of the host paths it declared. A bare
                            // `?` here would fall into the drop path, which
                            // reclaims — that path must mean cancellation
                            // only.
                            drop(sandbox_guards);
                            let fate = if engine.cfg.keep_failed_sandboxes {
                                let kept = engine.sandbox_on_disk(sandbox_teardown.dir());
                                sandbox_teardown.leave_for_diagnostics();
                                hplugin::error::SandboxFate::Kept(kept)
                            } else {
                                let upper = engine.fuse_upper(sandbox_teardown.dir());
                                sandbox_teardown.reclaim(upper);
                                hplugin::error::SandboxFate::Removed
                            };
                            // No slot is filled for a failure past the run;
                            // the box learns the sandbox's fate from an empty
                            // one, for a run that had a tree.
                            let managed = engine
                                .drivers_by_name
                                .get(&spec.driver)
                                .is_some_and(|d| d.managed);
                            let slot = crate::engine::failure_slot::FailureSlot::default()
                                .with_sandbox(managed.then_some(fate))
                                .with_streamed(streamed)
                                .after_run();
                            return Err(err.context(slot));
                        }
                    };

                    hcore::hmemoizer::set_phase("execute_cache:cache_locally");

                    // Partition produced outputs. A zero-copy passthrough (an
                    // uncached source file flagged by its producer — e.g.
                    // `@heph/fs:file`) skips the local cache entirely and is
                    // carried as its raw `OutputArtifact`, so the cache-write
                    // hot path does no file read, tar, or copy. Everything else
                    // is packed/stored by `cache_locally`. Order is irrelevant —
                    // `build_eresult` filters by (group, type), not position —
                    // so the two sets are simply concatenated below.
                    let mut passthrough: Vec<ResultArtifact> = Vec::new();
                    let mut to_cache: Vec<outputartifact::OutputArtifact> = Vec::new();
                    for artifact in artifacts {
                        if is_passthrough(use_tmp_cache, &artifact.content) {
                            passthrough.push(ResultArtifact::passthrough(artifact));
                        } else {
                            to_cache.push(artifact);
                        }
                    }

                    // Run `cache_locally` (and emit a LocalCacheWrite span)
                    // whenever the target is genuinely cacheable — even with
                    // zero outputs. Writing an empty manifest is what lets a
                    // no-output gate/check target (e.g. `go_lint_gate`,
                    // `go_format_check`) register a cache HIT on re-run; the
                    // read side already treats an empty-artifact manifest as a
                    // hit. Skip only the tmp/all-passthrough path
                    // (`use_tmp_cache`), which persists nothing.
                    let cached = if to_cache.is_empty() && use_tmp_cache {
                        Ok(Vec::new())
                    } else {
                        let write_addr = addr.format();
                        crate::engine::event::emit_scope(
                            &rs,
                            crate::engine::event::BuildEventKind::LocalCacheWriteStart {
                                addr: write_addr.clone(),
                            },
                            move |error| {
                                crate::engine::event::BuildEventKind::LocalCacheWriteEnd {
                                    addr: write_addr,
                                    error: error.map(crate::engine::event::ErrorDetail::into_message),
                                }
                            },
                            engine.cache_locally_with_host_paths(
                                rs.ctoken(),
                                &addr,
                                &hashin,
                                to_cache,
                                &host_paths,
                                use_tmp_cache,
                            ),
                        )
                        .await
                    };

                    let out = cached
                        .map(move |cached| {
                            let mut produced = passthrough;
                            produced
                                .extend(cached.into_iter().map(ResultArtifact::from_cache));
                            ExecutedArtifacts {
                                cached: produced,
                                meta: artifacts_meta,
                                streamed,
                            }
                        })
                        .with_context(|| format!("cache_locally {addr}"))
                        // A store that failed after a run that streamed: the
                        // failure says it streamed (D6.1c). A marker, not an
                        // empty slot: a slot would make the failure "kept",
                        // so a store failing under a cancel would be a stop
                        // or a failure depending on whether a TTY was attached.
                        .map_err(|e| {
                            crate::engine::failure_slot::RunStreamed::mark(e, streamed)
                        });

                    // Remote push: fire-and-forget on a background task (tracked
                    // by `bg_pending`, so the CLI/TUI stays open until it drains).
                    // Cacheable revisions only — tmp/uncacheable are never shared.
                    // `remote_enabled` gates it too: a target whose output embeds
                    // host-local paths (nix wrappers) must never be uploaded, or
                    // another machine pulls a wrapper pointing at a store path it
                    // doesn't have.
                    if out.is_ok() && !use_tmp_cache && def.target.cache.remote() {
                        engine.spawn_remote_upload(&rs, addr.clone(), hashin.clone());
                    }

                    // Post-write GC: record that this target's stale revisions
                    // are due a trim, skipping uncacheable/tmp entries which are
                    // ephemeral and would be dropped anyway.
                    //
                    // Recorded, not run: the trim needs the target lock, and
                    // this request is the builder holding it right here, so its
                    // `try_lock_target` could never succeed — exactly how
                    // `cache.history` came to be unenforced during a run.
                    // `RequestState::defer_trim` submits it later, onto the
                    // bookkeeping lane and still fire-and-forget.
                    if out.is_ok() && !use_tmp_cache {
                        rs.defer_trim(&addr, def.target.cache.history, hashin);
                    }

                    // Completion path of the sandbox teardown. The teardown is
                    // an RAII guard armed in `Engine::execute` when the path
                    // was claimed, and every exit resolves it exactly once,
                    // three ways:
                    //
                    // * Reaching this line enqueues the bridge-owned cleanup
                    //   closure, generation-guarded. That includes a *failed
                    //   cache write* (`out` is `Err` here after a successful
                    //   run) — deliberately, matching the old `defer!`: the
                    //   run itself succeeded, so there is no process log tail
                    //   riding on this sandbox's survival.
                    // * A *failing target* never gets here: the run error in
                    //   `Engine::execute` (once its failure slot is filled)
                    //   and the `artifacts_meta` error above both `reclaim`
                    //   the sandbox, or, under `--keep-failed-sandboxes`,
                    //   resolve as `leave_for_diagnostics` and keep it on
                    //   disk until the addr's next run.
                    // * A bare drop — cancellation or an unwind, and only
                    //   those — enqueues a generation-checked reclaim.
                    //
                    // The old `defer!` here also enqueued at drop time in this
                    // window, but *unguarded*: with cancellation now routine
                    // (cancel-on-abandonment), that handed the cleaner a
                    // `remove_dir_all` at an arbitrarily later time, racing the
                    // next execute of the same addr as it recreates this very
                    // directory. The generation check is what makes drop-time
                    // teardown safe in every ordering.
                    //
                    // Runs after `cache_locally`, which reads from the sandbox
                    // (`project_sandbox_cleanup_ordering`). SlotGuards drop
                    // first, having lived across that read; the bridge closure
                    // knows whether to rm the plain dir or the FUSE upper.
                    drop(sandbox_guards);
                    sandbox_teardown.complete(format!("{addr}"));

                    hcore::hmemoizer::clear_phase();
                    out
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }

    /// Refuse to write an in_place target's tree back when the sources moved
    /// under it.
    ///
    /// An in_place target (a formatter, a lint fixer) rewrites the very files it
    /// took as inputs, and the rewrite is derived from the bytes those inputs
    /// held when the run hashed them. Everything between that hash and this
    /// write-back — resolving deps, staging, executing, reading the cache — is a
    /// window in which the tree can move: an editor save, a `git checkout`, a
    /// concurrent run, a *sibling* in_place target in this very run.
    /// `materialize_codegen` writes unconditionally, so without this check the
    /// newer bytes are silently replaced by (stale bytes + transform), with no
    /// error and no diff.
    ///
    /// # What is checked, and why it is this and not the whole `hashin`
    ///
    /// The contract is "the files this target is about to overwrite still hold
    /// the bytes it hashed". That is a question about *this target's in_place
    /// output paths*, and it is answered by re-reading exactly the `@heph/fs`
    /// inputs covering them — `O(files written)`, not `O(transitive closure)`.
    ///
    /// It used to be answered by recomputing the whole `hashin` under a fresh
    /// request. That worked, and it cost the entire graph: `hashin` folds every
    /// dep's hashout, so reproducing it re-resolved every spec, def, package walk
    /// and provider probe beneath the target, with all twelve request memoizers
    /// empty. On a fully cached `run lint //go/large/...` over 2000 Go packages
    /// that was 1831 such requests re-resolving 26,768 nodes each, and it took
    /// the run from 8.8s to 45.5s — for a question about one file per target.
    ///
    /// The narrowed check is **more** sensitive where it applies, not less: a
    /// change in a watched file now trips it directly, where before it had to
    /// survive being folded into a digest alongside every other input, and a
    /// def-level change could in principle compensate it back to the same value.
    ///
    /// It is **less** sensitive in one deliberate way: a *dependency's* hashout
    /// moving mid-run no longer fails the write-back. That is the intended trade
    /// — the target is not about to overwrite its dependency, so a moved dep is
    /// a stale *output*, which the next run recomputes, and not the data loss
    /// this guard exists to prevent. Only the files being overwritten are
    /// irreplaceable.
    ///
    /// Called from inside the write-back's single flight, so it is scoped exactly
    /// like the write it guards: once per addr per request, never on a frozen run
    /// (which writes nothing at all), and a no-op for a target with no in_place
    /// output (nothing else overwrites its own inputs).
    ///
    /// A failure to re-read is *not* waved through: not being able to confirm the
    /// tree is precisely the case where overwriting it is unsafe.
    async fn check_in_place_inputs_unchanged(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
    ) -> anyhow::Result<()> {
        // No in_place output: nothing is about to be overwritten.
        if !has_in_place_output(&def.target.outputs) {
            return Ok(());
        }

        let addr = &def.target.addr;
        // Memoized on this request — the run already expanded these.
        let inputs = Arc::clone(&self)
            .expanded_inputs_for(rs.clone(), addr)
            .await
            .with_context(|| {
                format!("listing the inputs of {addr} to guard its in-place write-back")
            })?;
        // Only inputs that are *hashed* and that read a path being overwritten.
        // An in_place output the target never read is not something it
        // transformed, so there is no stale-transform hazard to guard — writing
        // it is the declared behaviour.
        let watched = in_place_watched_inputs(&def.target.outputs, &inputs)
            .with_context(|| format!("{addr}: guarding its in-place write-back"))?;
        if watched.is_empty() {
            return Ok(());
        }

        // One fresh request for the whole check. It exists only so the `@heph/fs`
        // reads below re-stat the tree instead of answering from this run's
        // snapshot: `cached_glob_walk` is keyed by `request_id`, and
        // `CachedWalker::file_hash` revalidates. Nothing else is resolved under
        // it, which is the entire difference from what this used to cost.
        let fresh = self.new_nested_hash_only_state(rs, addr.clone());
        for input_addr in watched {
            let before = Arc::clone(&self)
                .input_hashout(rs.clone(), &input_addr)
                .await
                .with_context(|| format!("reading the hash {input_addr} had when {addr} ran"))?;
            let after = Arc::clone(&self)
                .input_hashout(fresh.clone(), &input_addr)
                .await
                // Sealed for the same reason the whole-`hashin` recompute was:
                // the chain may carry request-property markers that
                // `classify_failure` refuses to record, which would leave a
                // non-zero exit with nothing printed.
                .map_err(|e| anyhow::anyhow!("{e:#}"))
                .with_context(|| {
                    format!(
                        "re-reading {input_addr} to confirm it still matches what {addr} \
                         transformed, before writing its in-place output back over it"
                    )
                })?;
            if before != after {
                // "changed while it ran" is asserted verbatim by
                // `e2e::codegen_in_place::in_place_refuses_to_write_back_over_a_changed_source`
                // — this is the sentence a user sees when their edit is what
                // stopped the write-back, and it is pinned on purpose.
                return Err(MovedSourceError(format!(
                    "{addr} rewrites {input_addr} in place, and it changed while it ran \
                     (hash {before} → {after}). Its output was computed from the older bytes, \
                     so writing it back would discard the newer ones — nothing was written. \
                     Re-run once the tree is settled."
                ))
                .into());
            }
        }
        Ok(())
    }

    /// The combined hashout of an input, as this request sees it — what it
    /// contributes to a dependent's `hashin`.
    ///
    /// Sorted and joined rather than compared as a set: an `@heph/fs` file addr
    /// yields one artifact and a glob addr yields one per matched file, and for
    /// a glob the *set* of files is as much a change as any file's bytes.
    async fn input_hashout(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<String> {
        let res = self
            .result_addr(rs, addr, OutputMatcher::None, &ResultOptions::default())
            .await?;
        let mut hashouts: Vec<&str> = res
            .artifacts_meta
            .iter()
            .map(|m| m.hashout.as_str())
            .collect();
        hashouts.sort_unstable();
        Ok(hashouts.join(","))
    }

    /// What `input`'s key record holds of its dep as this request resolves it:
    /// its [`keyed_entries`](crate::engine::meta::keyed_entries), sorted as
    /// the record writes them. Cloned: only the fixpoint check, a cold path,
    /// reads it.
    async fn keyed_input_entries(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        input: &Input,
    ) -> anyhow::Result<Vec<ArtifactMeta>> {
        let res = self
            .result_addr(
                rs,
                &input.r#ref.r#ref,
                OutputMatcher::None,
                &ResultOptions::default(),
            )
            .await?;
        let mut keyed: Vec<ArtifactMeta> =
            crate::engine::meta::keyed_entries(&input.r#ref, &res.artifacts_meta)?
                .cloned()
                .collect();
        keyed.sort_unstable_by(|a, b| {
            (a.hashout.as_str(), a.group.as_str(), a.kind).cmp(&(
                b.hashout.as_str(),
                b.group.as_str(),
                b.kind,
            ))
        });
        Ok(keyed)
    }

    /// The files of an `@heph/fs` input as this request sees them: each one's
    /// root-relative path and the hashout bound to it.
    ///
    /// Keyed by path, unlike [`Self::input_hashout`]: a hashout is bound to its
    /// path (`hwalk::fs_entry_hashout`), so hashouts alone cannot tell a file
    /// whose bytes moved from a file that was replaced by another.
    async fn fs_input_entries(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<rustc_hash::FxHashMap<std::path::PathBuf, String>> {
        let res = self
            .result_addr(rs, addr, OutputMatcher::All, &ResultOptions::default())
            .await?;
        let mut entries = rustc_hash::FxHashMap::default();
        for artifact in &res.artifacts {
            let hashout = artifact
                .hashout()
                .with_context(|| format!("hashing a file of {addr}"))?;
            for path in artifact
                .entry_paths()
                .with_context(|| format!("listing the files of {addr}"))?
            {
                entries.insert(path, hashout.clone());
            }
        }
        Ok(entries)
    }

    /// Whether the tree the fixpoint recompute (`fresh`) read is the tree this
    /// run (`rs`) read, plus exactly what the write-back wrote — so that the key
    /// recomputed from it describes the revision this run produced. `Ok(None)`
    /// when it is; otherwise the first difference found.
    ///
    /// `hashin` folds the driver, the def hash and the hashout of every hashed
    /// input the request expanded; each is compared. The def must hash the same
    /// on both requests, and both must have expanded the same hashed inputs. A
    /// non-fs input (a dependency) must hash the same on both. An `@heph/fs`
    /// input is compared path by path, and only once its per-path files are
    /// shown, on each request, to be exactly the hashout that request's
    /// `hashin` folded: an unwritten path must keep its bytes; a written path
    /// must hold exactly the bytes the write-back put there (a written symlink
    /// refuses, its target's bytes being unknown); a path the run did not read
    /// may appear only if the write-back created it, with those bytes; no path
    /// the run read may be gone. Anything else is an edit that reached the
    /// recomputed key but not the revision.
    ///
    /// Cheap where it matters: the run's side is memoized on `rs`, the fresh
    /// side's expansion and input hashouts on `fresh` by the `meta` recompute
    /// that preceded this, and an fs input's files are a per-request glob walk
    /// the recompute already paid for. Only reached when the write-back moved
    /// the tree.
    async fn fixpoint_describes_this_run(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        fresh: &Arc<RequestState>,
        addr: &Addr,
        written: &WrittenPaths,
    ) -> anyhow::Result<Option<FixpointRefusal>> {
        use FixpointRefusalKind as K;

        let ran = Arc::clone(&self)
            .get_def_no_track(rs.clone(), addr)
            .await
            .with_context(|| format!("reading the def {addr} ran with"))?;
        let recomputed = Arc::clone(&self)
            .get_def_no_track(fresh.clone(), addr)
            .await
            .with_context(|| format!("re-reading the def of {addr} for its fixpoint"))?;
        if ran.driver != recomputed.driver || ran.target_def.hash != recomputed.target_def.hash {
            return Ok(Some(FixpointRefusal::target(K::DefChanged)));
        }

        // Both memoized: the run expanded `rs`'s, the `meta` recompute `fresh`'s.
        let inputs = Arc::clone(&self)
            .expanded_inputs_for(rs.clone(), addr)
            .await
            .with_context(|| format!("listing the inputs {addr} ran with"))?;
        let fresh_inputs = Arc::clone(&self)
            .expanded_inputs_for(fresh.clone(), addr)
            .await
            .with_context(|| format!("re-listing the inputs of {addr} for its fixpoint"))?;
        // `hashin` folds one record per hashed input of the request it ran on,
        // so the recompute must have expanded the same ones. Both expanded the
        // same def (its hash is equal above), so they pair index by index; each
        // pair must agree on the whole ref (selection and filters) and mode,
        // which the record binds.
        fn hashed(inputs: &[Input]) -> Vec<&Input> {
            inputs.iter().filter(|i| i.hashed).collect()
        }
        let (ran_inputs, fresh_hashed) = (hashed(&inputs), hashed(&fresh_inputs));
        if ran_inputs.len() != fresh_hashed.len()
            || ran_inputs
                .iter()
                .zip(&fresh_hashed)
                .any(|(a, b)| a.r#ref != b.r#ref || a.mode != b.mode)
        {
            return Ok(Some(FixpointRefusal::target(K::InputSetChanged)));
        }

        for input in &ran_inputs {
            let input_addr = &input.r#ref.r#ref;
            let before_keyed = Arc::clone(&self)
                .keyed_input_entries(rs.clone(), input)
                .await
                .with_context(|| format!("reading the hash {input_addr} had when {addr} ran"))?;
            let after_keyed = Arc::clone(&self)
                .keyed_input_entries(fresh.clone(), input)
                .await
                .with_context(|| {
                    format!("re-reading the hash of {input_addr} for the fixpoint of {addr}")
                })?;
            if !hbuiltins::pluginfs::is_fs_addr(input_addr) {
                if before_keyed != after_keyed {
                    return Ok(Some(FixpointRefusal::input(K::Changed, input_addr)));
                }
                continue;
            }
            // An `@heph/fs` input is compared path by path below, so only its
            // keyed hashouts are set against its files.
            let joined_hashouts = |keyed: &[ArtifactMeta]| {
                let mut hashouts: Vec<&str> = keyed.iter().map(|m| m.hashout.as_str()).collect();
                hashouts.sort_unstable();
                hashouts.join(",")
            };
            let before_hashout = joined_hashouts(&before_keyed);
            let after_hashout = joined_hashouts(&after_keyed);
            let before = Arc::clone(&self)
                .fs_input_entries(rs.clone(), input_addr)
                .await
                .with_context(|| format!("reading the files {input_addr} had when {addr} ran"))?;
            let after = Arc::clone(&self)
                .fs_input_entries(fresh.clone(), input_addr)
                .await
                .with_context(|| {
                    format!("re-reading the files of {input_addr} for the fixpoint of {addr}")
                })?;
            // The per-path maps stand for the hashouts the two keys folded only
            // if they add up to them: a second read of the input (this one asks
            // for its artifacts, `meta` did not) that saw another tree, two
            // artifacts at one path, or one artifact spanning several would
            // otherwise compare something other than what was hashed.
            if joined_sorted_hashouts(&before) != before_hashout
                || joined_sorted_hashouts(&after) != after_hashout
            {
                return Ok(Some(FixpointRefusal::input(
                    K::EntriesInconsistent,
                    input_addr,
                )));
            }
            // Every path the recompute found holds what the run read, or what
            // the write-back wrote there.
            for (path, hashout) in &after {
                let refusal = match written.get(path) {
                    Some(None) => Some(K::WrittenSymlink),
                    Some(Some(content)) => {
                        let expected = path.to_str().map(|p| hwalk::fs_entry_hashout(p, content));
                        (expected.as_ref() != Some(hashout)).then_some(K::WrittenButDiverged)
                    }
                    None => match before.get(path) {
                        Some(h) if h == hashout => None,
                        Some(_) => Some(K::Changed),
                        None => Some(K::Appeared),
                    },
                };
                if let Some(kind) = refusal {
                    return Ok(Some(FixpointRefusal::file(kind, input_addr, path)));
                }
            }
            // And every path the run read is still there.
            if let Some(path) = before.keys().find(|p| !after.contains_key(*p)) {
                return Ok(Some(FixpointRefusal::file(K::Removed, input_addr, path)));
            }
        }
        Ok(None)
    }

    /// Register the just-executed in_place target's cache entry under the key a
    /// subsequent run will compute, so re-running an idempotent transform on the
    /// already-transformed tree is a no-op cache hit.
    ///
    /// Called only on the execute path, *after* `materialize_codegen` has written
    /// the transformed files back to the tree. We recompute the target's `hashin`
    /// against that post-write-back state using a *fresh* request (the `@heph/fs`
    /// inputs are cache-off and memoized per request, so a new request re-reads
    /// the just-written files and yields exactly the `hashin` the next run will
    /// see), then duplicate this run's primary cache revision under it.
    ///
    /// This is faithful to how `@heph/fs` actually hashes inputs (content +
    /// exec-bit): the key is derived from the real tree, not from output content
    /// hashes that the next run would never reproduce. Because the hash tracks
    /// content (and the write-back leaves an already-correct file byte-for-byte
    /// identical), re-reading the post-write-back tree reproduces the same key,
    /// so the hit is stable across repeated runs. Best-effort: any failure leaves
    /// the primary entry intact and the next run simply re-executes.
    ///
    /// The recomputed key is stored only when it describes the revision filed
    /// under it: the fresh request must have read exactly the tree this run read,
    /// except that each path in `written` (the paths the write-back moved) holds
    /// exactly what the write-back put there. See
    /// [`Self::fixpoint_describes_this_run`].
    ///
    /// **An `in_place` transform must be idempotent** (D23): the entry filed
    /// here claims that running the target over its own output reproduces that
    /// output. A non-idempotent tool is served a wrong hit, and, with codegen
    /// off the def hash (D13), so is the same target switched to `copy` or no
    /// codegen (E4). A failed run never reaches here: its write-back
    /// ([`Self::materialize_codegen_on_failure`]) files no revision and
    /// registers no fixpoint.
    async fn maybe_store_fixpoint(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        hashin: &str,
        written: &WrittenPaths,
    ) -> anyhow::Result<()> {
        // The fresh request below runs on its own cancellation token (unlinked
        // from this build), so refuse to start once the original build is
        // cancelled — the fixpoint is a pure optimization and must never delay a
        // Ctrl-C teardown.
        if rs.ctoken().is_cancelled() {
            return Ok(());
        }
        // Only in_place targets mutate their own inputs, so only they can reach a
        // fixpoint. (Frozen runs never write, hence never get here.)
        if !has_in_place_output(&def.target.outputs) {
            return Ok(());
        }

        let addr = def.target.addr.clone();
        // Fresh request → fs inputs re-stat the post-write-back tree, yielding the
        // exact hashin the NEXT run will compute.
        let fresh = self.new_nested_hash_only_state(rs, addr.clone());
        let fixpoint = match Arc::clone(&self).meta(fresh.clone(), &addr).await {
            Ok(m) => m.hashin,
            Err(e) => {
                // Optimization only: the primary entry is already cached.
                //
                // `HashUnknownError` lands here whenever a cacheable dep is not
                // cached at its post-write-back inputs — which is exactly the
                // shape whose fixpoint would be unsound anyway: the recomputed
                // key folds that dep's NEW hashout, while the artifacts being
                // filed under it were produced from the old one. Skipping is
                // both the safe answer and the correct one.
                tracing::debug!(error = %format!("{e:#}"), %addr, "fixpoint: meta recompute failed");
                return Ok(());
            }
        };
        if fixpoint == hashin {
            // Tree already at the fixpoint (idempotent run changed nothing).
            return Ok(());
        }
        // The recomputed key describes the tree the fresh request read. The
        // revision about to be filed under it was produced from the tree *this
        // run* read, plus what the write-back wrote — and nothing above makes
        // those the same tree. An edit landing between the write-back guard and
        // the recompute (a new file under an input glob, a changed byte in a file
        // the write-back left alone) is folded into the key while the revision
        // never processed it. Every later run would then hit a key that maps to
        // an output it does not describe, and the write-back on that hit would
        // put the revision's copy of the edited file back over the edit. So the
        // key is stored only when the fresh tree is this run's tree plus the
        // written paths, and nothing else (#544).
        match Arc::clone(&self)
            .fixpoint_describes_this_run(rs, &fresh, &addr, written)
            .await
        {
            Ok(None) => {}
            Ok(Some(refusal)) => {
                tracing::debug!(
                    %addr,
                    reason = ?refusal.kind,
                    input = refusal.input.as_ref().map(tracing::field::display),
                    path = refusal.path.as_deref().map(|p| tracing::field::display(p.display())),
                    "fixpoint: the recomputed tree is not the run's tree plus its write-back; not stored"
                );
                return Ok(());
            }
            Err(e) => {
                tracing::debug!(error = %format!("{e:#}"), %addr, "fixpoint: input comparison failed");
                return Ok(());
            }
        }
        // Blob copy is synchronous IO — run it off the async poll like every
        // other cache write (see `cache_artifact_locally`).
        let primary = hashin.to_string();
        let dup = hcore::blocking::run(enclose!(
            (self => engine, addr, fixpoint, primary) move || {
                engine.duplicate_cache_revision(&addr, &primary, &fixpoint)
            }
        ))
        .await;
        if let Err(e) = dup {
            // Best-effort: the primary cache entry is already written, so a
            // failure here just means the next run re-executes instead of
            // hitting the fixpoint. Never fail a successful build over it.
            tracing::debug!(error = %format!("{e:#}"), %addr, "fixpoint: duplicate cache revision failed");
        }
        Ok(())
    }

    /// Probe the **local** manifest for `(addr, hashin)` and decide whether it is
    /// a usable hit, emitting `LocalCacheHit` and the target's `CacheOutcome`
    /// on a hit. Returns the parsed
    /// manifest so the per-caller output read in
    /// [`execute_and_cache`](Self::execute_and_cache) reuses it instead of
    /// re-reading + re-deserializing it from the cache backend.
    ///
    /// A miss emits **nothing** here: this runs twice per cold target (the
    /// optimistic probe under the read lock, then the re-check under the write
    /// lock), so emitting the miss inside the probe double-counted every cold
    /// target in the hit/miss stats. The caller emits `LocalCacheMiss` exactly
    /// once, at the settled miss under the write lock — see
    /// [`resolve_locked_inner`](Self::resolve_locked_inner). Only one probe can
    /// hit (a hit returns before the second probe runs), so the hit emission
    /// stays here.
    ///
    /// Neither event is emitted for a hash-only request. Those are nested
    /// recomputes — the in_place write-back guard re-deriving a dep's `hashout`
    /// (see [`Self::meta`]) — not resolutions a user asked for, and the same
    /// addr is probed again by the real request that wraps them. They carry no
    /// event sender, so the TUI and CI summaries never saw them either way, but
    /// hooks (telemetry, the GHA summary) are dispatched regardless of the
    /// sender and were counting each nested probe as another hit.
    ///
    /// A local manifest is not proof of residency: a revision whose manifest was
    /// mirrored from a remote (see
    /// [`probe_remote_revision`](Self::probe_remote_revision)) may name blobs that
    /// were never downloaded, because nothing has needed them yet. The probe does
    /// **not** try to settle that here — it costs a manifest GET plus a prefix
    /// LIST, per addr, per run, under the per-addr lock, and on an interior node
    /// of a remote-served graph it proves the obtainability of bytes no caller
    /// will ever open. Residency is settled per caller, over the blobs that caller
    /// actually reads, in [`execute_and_cache`](Self::execute_and_cache):
    ///
    /// - **everything it needs is local** → served from the local cache, no
    ///   network at all. A hashout-only caller is always in this case: it needs no
    ///   blob (see [`needed_artifacts`](Self::needed_artifacts)).
    /// - **something is missing** → force [`LockedResolution::remote`] and pull
    ///   just those blobs.
    /// - **missing, and the remote answers "absent"** (no readable remote, remote
    ///   opted out for this target, the revision is gone, or a transport error
    ///   that `fetch_manifest`/`fetch_blob` reports as absence) → the read returns
    ///   "unavailable" and the target is rebuilt, fail-soft, exactly as a plain
    ///   miss would have been — with the freshly-produced `hashout`s reconciled
    ///   against this manifest's, so a dependent that already folded the cached
    ///   ones can never end up carrying a key for bytes that no longer exist.
    ///
    /// Only *absence* is fail-soft. A transfer that starts and then errors, or a
    /// temp-dir failure, propagates out of `pull_missing_blobs` and fails the run;
    /// it is not turned into a rebuild.
    ///
    /// **Liveness (I3, I4).** This is the one place a local hit is decided, so
    /// it is where the host paths an entry declares are checked: one `stat`
    /// each, in the manifest read's blocking job. An entry with a path gone is
    /// [`Probe::Stale`], never a hit — before `LocalCacheHit` and before any
    /// dependent folds its `hashout`. A stat error other than "gone" fails the
    /// target.
    ///
    /// **Max age (D27).** Likewise for a target with `max_age_local`: an entry
    /// older than it, measured from its `written_at` to the root request's
    /// start, is [`Probe::Stale`]. Only such a target reads `written_at`.
    async fn probe_cache_manifest(
        &self,
        rs: &Arc<RequestState>,
        addr: &Addr,
        hashin: &str,
        max_age: Option<hplugin::driver::MaxAgeLocal>,
    ) -> anyhow::Result<Probe> {
        let max_age = max_age.map(|max_age| crate::engine::local_cache::MaxAgeProbe {
            max_age,
            request_start_ms: rs.data.started_at_ms,
        });
        let probe = match self.probe_manifest_blocking(addr, hashin, max_age).await? {
            None => Probe::Absent,
            Some((manifest, None)) => Probe::Live(Arc::new(manifest)),
            Some((manifest, Some(reason))) => {
                tracing::debug!(%addr, hashin, ?reason, "local cache entry is stale");
                Probe::Stale {
                    reason,
                    manifest: Arc::new(manifest),
                }
            }
        };
        if matches!(probe, Probe::Live(_)) && !rs.hash_only() {
            // Every `Live` returned here settles the cell as a local hit — the
            // optimistic probe, the contended late hit and the write-lock
            // re-check all return it straight away — so the target's outcome
            // goes out with the tier event, once.
            let addr_s = addr.format();
            rs.emit(crate::engine::event::BuildEventKind::LocalCacheHit {
                addr: addr_s.clone(),
            });
            rs.emit(crate::engine::event::BuildEventKind::CacheOutcome {
                addr: addr_s,
                outcome: hcore::events::CacheOutcomeKind::LocalHit,
                reason: None,
                stale_host_path: None,
            });
        }
        Ok(probe)
    }

    /// Delete the manifest(s) of a [`Probe::Stale`] entry. Only a
    /// [`MANIFEST_V3`](crate::engine::local_cache::MANIFEST_V3) declares host
    /// paths, so it is the only manifest an entry can be stale by a gone path;
    /// an expired entry loses every manifest it has, since an older one left
    /// behind would be read next. The caller holds the entry's write lock (I5):
    /// no reader is riding it and no other writer is replacing it. Its blobs
    /// are left to GC, or overwritten by the re-run under the same names.
    async fn delete_stale_manifest(
        &self,
        addr: &Addr,
        hashin: &str,
        reason: &StaleReason,
    ) -> anyhow::Result<()> {
        use crate::engine::local_cache::{MANIFEST_V3, MANIFESTS};
        let names: &'static [&'static str] = match reason {
            StaleReason::HostPathGone { .. } => &[MANIFEST_V3],
            StaleReason::MaxAgeLocal { .. } => &MANIFESTS,
        };
        let (cache, a, h) = (self.local_cache.clone(), addr.clone(), hashin.to_owned());
        hcore::blocking::run(move || cache.delete_all(&a, &h, names))
            .await
            .with_context(|| format!("deleting the stale cache entry of {addr}"))
    }

    /// Public, tracked. Records `parent → addr` in `dep_dag` and updates `parent`
    /// before delegating to the memoizer. External callers (provider executor,
    /// query stream, `collect_transitive_deps`) use this.
    ///
    /// Internal callers that have already done their own cycle tracking + parent
    /// update (e.g. `result_addr`, `inner_result_addr`, `get_def_inner` resolving
    /// its own spec) must call `get_def_no_track` instead to avoid a spurious
    /// self-edge.
    #[async_recursion]
    pub async fn get_def(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<ExtendedTargetDef>> {
        crate::engine::credential_flight::debug_assert_no_producer_flight("get_def", addr);
        rs.track_dep(addr).map_err(anyhow::Error::new)?;
        let rs = rs.with_parent(addr.clone());
        self.get_def_no_track(rs, addr).await
    }

    pub async fn get_def_no_track(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<ExtendedTargetDef>> {
        rs.data
            .mem_def
            .once(
                AddrKey(addr.clone()),
                enclose!((self => engine, rs, addr) move || async move {
                    engine.get_def_inner(rs, &addr, true).await.stage(Boundary::GetDef, &addr)
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }

    pub async fn get_direct_def(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<ExtendedTargetDef>> {
        rs.track_dep(addr).map_err(anyhow::Error::new)?;
        let rs = rs.with_parent(addr.clone());
        self.get_def_inner(rs, addr, false)
            .await
            .stage(Boundary::GetDef, addr)
    }

    async fn get_def_inner(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        apply_transitive: bool,
    ) -> anyhow::Result<Arc<ExtendedTargetDef>> {
        // Use _no_track: get_def (or get_direct_def) already updated parent=addr
        // before invoking us. Tracked get_spec here would record addr→addr.
        // A not-found's package is listed only once a record is made of it
        // (`prime_not_found`): a candidate `skip_unresolvable` drops lists
        // nothing.
        let spec = Arc::clone(&self)
            .get_spec_no_track(rs.clone(), addr)
            .await?;

        // A family has no def until its required params are bound (I2): here,
        // so every way to a def (`result`, `invoke`, a dep, `${src://…}`)
        // refuses it before the driver sees its unsubstituted config.
        if let Some(refused) = crate::engine::params::family_unbound(addr, spec.meta.as_deref()) {
            return Err(refused);
        }

        let driver = match self.drivers_by_name.get(&spec.driver) {
            Some(driver) => driver,
            None => {
                // The failure points at the `driver` option: its index.
                rs.load_source_index(addr).await;
                return Err(self.driver_not_found(&spec.driver));
            }
        };

        let parsed = driver
            .driver
            .parse(
                ParseRequest {
                    request_id: rs.request_id().to_string(),
                    target_spec: Arc::clone(&spec.spec),
                },
                rs.ctoken(),
            )
            .await;
        let res = match parsed {
            Ok(res) => res,
            Err(e) => {
                // A refused spec points at the option it names: its index.
                // A cancelled parse shows no diagnostic, so loads none.
                if !crate::engine::discovery::is_cancellation(&rs, &e) {
                    rs.load_source_index(addr).await;
                }
                return Err(match unknown_option_diagnostic(&e, &driver.name) {
                    // The diagnostic says the refusal and keeps the driver's
                    // words as hints: the chain is not shown again as causes.
                    Some(d) => e.context(d),
                    None => e.context(format!("{} parse", driver.name)),
                });
            }
        };
        // On the driver's inputs alone, before the engine appends its own
        // (deferred and credential edges carry no name and would read as
        // mixed). Defs are memoized: one scan per def.
        let parsed_def = res.target_def;
        check_dep_names(&parsed_def, &driver.name)?;
        let mut def = rewrite_query_inputs(parsed_def, addr, &spec.provider);
        // Expand the engine-baked `//@heph/introspect:outputs` magic input into
        // one `@heph/fs` input per declared output path of this target. Done
        // here (the single seam where `def.inputs` is finalized) so transitive
        // collection below and every downstream consumer — hashing and
        // execution alike — see the synthesized fs inputs and never the magic
        // addr, which no provider serves.
        crate::engine::expand::expand_introspect_inputs(&mut def)
            .with_context(|| format!("{addr}: expanding its introspect:outputs input"))?;

        // Deferred values: every `${read://…}` in the target's *config*, at any
        // nesting depth, becomes a `hashed: true, runtime: false` input appended
        // to the def the driver just returned.
        //
        // Here, and by the host, for the reason the module docs give: both of the
        // obligations a driver could have had — collect the edges, substitute the
        // values — fail silently, and a missed edge means the producer never
        // builds and the value never enters the key. Appending *after* the driver
        // computed `def.hash` is also what makes the def hash cover the
        // unresolved reference while the producer's content still reaches
        // `hashin` — the correct behaviour as a consequence of where the work
        // happens rather than as a rule anyone follows.
        let deferred_refs = self.deferred_refs(&spec.spec, &spec.driver)?;
        def.inputs
            .extend(crate::engine::deferred::inputs_for(&deferred_refs));

        let (all_transitive, merged_transitives) = if apply_transitive {
            let (sb, merged) = Arc::clone(&self)
                .collect_transitive_deps(rs.clone(), addr, &def.inputs)
                .await?;

            (if sb.empty() { None } else { Some(sb) }, merged)
        } else {
            (None, MergedTransitives::default())
        };

        // The entrypoint attribute is the parse's (R13): carried across
        // `apply_transitive` — a driver, or a plugin across the ABI, that does
        // not echo it back must not turn an entrypoint into a buildable,
        // cacheable target — and a transitive form that names a different one
        // is refused rather than believed.
        let parsed_entrypoint = def.entrypoint;
        // `resources` likewise: what a target reserves is its config's, and a
        // driver that rebuilds its def in `apply_transitive` (a cdylib across
        // the ABI) must not drop the declaration or its lowered default. And
        // `timeout`: a driver that does not echo it back must not lift the
        // limit, nor one that rewrites it move it.
        let mut def = match &all_transitive {
            Some(sb) if !sb.empty() => {
                let parsed_resources = def.resources.clone();
                let parsed_timeout = def.timeout;
                let res = driver
                    .driver
                    .apply_transitive(
                        ApplyTransitiveRequest {
                            request_id: rs.request_id().to_string(),
                            target_def: def,
                            sandbox: sb.clone(),
                        },
                        rs.ctoken(),
                    )
                    .await
                    .with_context(|| "apply transitive")?;

                let mut transitive = res.target_def;
                match (parsed_entrypoint, transitive.entrypoint) {
                    (parsed, Some(after)) if parsed != Some(after) => anyhow::bail!(
                        "{addr}: driver `{}` changed the target's entrypoint attribute when \
                         applying transitive deps ({parsed:?} at parse, {after:?} after); an \
                         entrypoint is decided by `parse` alone",
                        spec.driver
                    ),
                    _ => transitive.entrypoint = parsed_entrypoint,
                }
                transitive.resources = parsed_resources;
                transitive.timeout = parsed_timeout;
                transitive
            }
            _ => def,
        };

        // In-place codegen persists TWO cache revisions per logical input state:
        // the primary (keyed over the pre-transform tree) and the fixpoint (keyed
        // over the post-write-back tree). Double the GC history so `cache.history`
        // still retains that many input *states*, not half as many. Applied here,
        // on the final def, so BOTH GC paths that read `def.cache.history` — the
        // post-write trim and the `heph gc` sweep — inherit it. The exec hash does
        // not include `cache`, so this never invalidates existing cache entries.
        if def.cache.history > 0 && has_in_place_output(&def.outputs) {
            def.cache.history = def.cache.history.saturating_mul(2);
        }

        // An entrypoint is never cached, whatever its driver's parse said and
        // whatever default reached it. Forced here, from the def's attribute,
        // because every cache decision downstream reads `def.cache` before
        // anything executes — a zero-output remote "hit" must never make
        // `go test` a no-op (I6, D43).
        if def.entrypoint.is_some() {
            def.cache = crate::engine::driver::targetdef::CacheConfig::off();
        }

        if def.hash.is_empty() {
            anyhow::bail!("missing hash");
        }
        // I9: a `${runtime_read://…}` adds nothing to `hashin`, so without a
        // marker a heph that predates the kind (which reads it as literal
        // text) computes this target's key too, and can put a literal-stamped
        // artifact into a shared cache. Folded in here, on the final def —
        // after `apply_transitive`, which may rebuild the hash — and only for
        // a target that carries one, so every other target keeps its key.
        if crate::engine::deferred::has_runtime_read(&deferred_refs) {
            def.hash
                .extend_from_slice(crate::engine::deferred::RUNTIME_READ_DEF_HASH_MARKER);
        }

        // Scratch references: resolve each to its declaration and reject an
        // incoherent set (a non-scratch addr, two claiming one env var, two
        // mounting over each other). Done here, on the finalized def, so every
        // driver gets the checks and a BUILD-file mistake surfaces at `get_def`
        // — where the author is still looking at the file — rather than as a
        // mount that quietly does nothing much later.
        //
        // Returns immediately for a target with no references, which is nearly
        // all of them.
        self.resolve_scratch(&rs, addr, &def.inputs).await?;

        // Credential references: same seam, same reasoning. Resolving here means
        // a reference to the wrong kind of target, or two credentials claiming
        // one environment variable, is reported by `heph query` and
        // `heph inspect def` — where the author is still looking at the BUILD
        // file — rather than only when something eventually executes. It
        // acquires nothing: the chain walk and the material live behind
        // `execute`, which a cache hit never reaches.
        let resolved_credentials = self.resolve_credentials(&rs, addr, &def.inputs).await?;
        // A deferred value a *credential declaration* names becomes an input on
        // this target, not on the credential.
        //
        // A credential's own `get_def` is never called on a build path — a
        // reference resolves through `get_spec` + `parse_declaration` — so an edge
        // appended to its def would never be resolved and would reach no key at
        // all. A value that shapes a run and moves no cache key is the
        // silently-wrong-build direction; carrying it here makes the producer an
        // ordinary hashed dependency of the thing that actually uses it.
        for rc in &resolved_credentials {
            def.inputs
                .extend(crate::engine::deferred::inputs_for_labelled(
                    &rc.deferred,
                    Some(&rc.addr),
                ));
        }

        // Validate approval notices against the finalized input set at definition
        // time — before any result resolution or execution — so a notice naming a
        // non-existent input group fails fast and identically on every path.
        Self::validate_approval(&spec, addr, def.inputs.iter().map(|i| i.origin_id.as_str()))
            .with_context(|| "approval")?;
        // Same seam for `resources`: a pool the engine does not have fails at
        // definition time, on every path, and so in `heph validate`.
        def.demand = self.validate_resources(addr, &def.resources)?;
        self.validate_resource_refs(addr, &deferred_refs, &def.demand)?;
        // EP2, after cache is forced off above: endpoints are an entrypoint's
        // alone, every reference names a declared one and every declared one
        // is referenced. Read from the one walk's typed refs.
        let endpoints = spec.meta.as_deref().map_or(&[][..], |m| &m.endpoints[..]);
        Self::validate_endpoint_refs(addr, &deferred_refs, endpoints, def.entrypoint.is_some())?;
        if endpoints.iter().any(|e| e.program.is_some()) {
            Arc::clone(&self)
                .validate_endpoint_programs(&rs, addr, &def, endpoints)
                .await?;
        }

        Ok(Arc::new(ExtendedTargetDef {
            target_def: Arc::new(def),
            applied_transitive: all_transitive,
            driver: spec.driver.clone(),
            merged_transitives,
        }))
    }

    /// The deps' `transitive`s merged into one sandbox, and who declared
    /// each entry of it. Also a credential's fetch sandbox's, for its
    /// source's tools (`credential_tools_transitive`).
    pub(crate) async fn collect_transitive_deps(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        declarer: &Addr,
        inputs: &[Input],
    ) -> anyhow::Result<(Sandbox, MergedTransitives)> {
        // Hash-only inputs (`hash_deps`) don't participate in the runtime
        // sandbox, so their transitive sandbox state must not leak in either.
        //
        // A `${src://x:y}` edge is the third case: staged, so `runtime: true`,
        // but excluded here. Writing it asks for a *path*; it does not ask to
        // inherit the producer's `transitive` tools, deps and env — which
        // `apply_transitive` would fold into this target's def hash from
        // `std::env::var`, so a consumer's key would move with the host
        // environment of a target it only wanted a filename from.
        let futures = inputs
            .iter()
            .filter(|i| {
                i.runtime
                    && !i
                        .annotations
                        .contains_key(crate::engine::deferred::DEFERRED_SRC_ANNOTATION)
            })
            .enumerate()
            .map(|(i, input)| {
                let input_ref = &input.r#ref;
                enclose!((self => engine, rs) async move {
                    let dep = &input_ref.r#ref;
                    let spec = match Arc::clone(&engine).get_spec(rs.clone(), dep).await {
                        Ok(spec) => spec,
                        Err(e) => {
                            // Boxed, as in `input_def`: an edge's future holds
                            // a pointer for this failure-only path (FQ round 2 N-1).
                            return Err(Box::pin(rs.missing_dep_or(
                                e,
                                dep,
                                declarer,
                                crate::engine::expand::DeclaredIn::Own(input.origin),
                                || crate::engine::deferred::declared_origin(input),
                                |e| hplugin::diagnostic::with_stage(e, Boundary::GetSpec, dep),
                            ))
                            .await);
                        }
                    };

                    // For transparent targets (groups), use the pre-computed applied_transitive
                    // which already recursively aggregates all nested deps' transitives.
                    // For all other targets, use spec.transitive directly.
                    // Important: avoid calling get_def on non-transparent targets here — get_def
                    // calls collect_transitive_deps which would re-enter the mem_def memoizer
                    // and deadlock on cyclic dep graphs.
                    // A group's members declared what it merged: its def's
                    // record says which, for this merge's own.
                    let mut group = None;
                    let transitive = if spec.driver == hbuiltins::plugingroup::DRIVER_NAME {
                        let dep_def = Arc::clone(&engine)
                            .get_def(rs.clone(), &input_ref.r#ref)
                            .await
                            .with_context(|| format!("get def for group: {:?}", input_ref))?;
                        let transitive = dep_def.applied_transitive.clone();
                        group = Some(dep_def);
                        transitive
                    } else if spec.transitive.empty() {
                        // Nothing to contribute. Checked before the clone because
                        // `transitive` is an opt-in BUILD-file feature
                        // (`target(..., transitive = {...})`) that most targets never
                        // use — every Go target builds its spec with an empty one — so
                        // this is the common case on every dependency edge in the
                        // graph, which is the largest per-run count in the engine.
                        // Merging an empty sandbox is a no-op, so skipping it here
                        // reaches the same `sb` while dropping the clone and, below,
                        // the `id` that only a merge would ever have read.
                        None
                    } else {
                        Some(spec.transitive.clone())
                    };

                    if let Some(transitive) = transitive {
                        // `frozen_hash_str` digests the whole addr and formats it, so
                        // build the id only once something will actually merge under
                        // it. Frozen: the id reaches the consumer's def hash.
                        let hash = spec.addr.frozen_hash_str();
                        let id = crate::engine::expand::transitive_id(&hash, i);
                        anyhow::Ok(Some((id, transitive, spec, group)))
                    } else {
                        anyhow::Ok(None)
                    }
                })
            });

        let results = crate::engine::fanout::join_all_failable(futures, rs.fail_fast())
            .await
            .map_err(shared_members)?;

        let mut sb = Sandbox::default();
        let mut merged = MergedTransitives::default();
        for (id, transitive, spec, group) in results.into_iter().flatten() {
            merged.merge(
                &mut sb,
                transitive,
                &id,
                &spec.addr,
                group.as_deref().map(|g| &g.merged_transitives),
            );
        }

        Ok((sb, merged))
    }

    /// For `heph query <addr>` (D5): resolve `addr`'s spec and, when it fails
    /// because a source file the provider read for it did not evaluate, record
    /// that file as the request's culprit, as `run` does (its box, exit 1),
    /// and return true. Any other outcome records nothing and returns false:
    /// the walk reports it as it always did.
    pub async fn record_file_culprit(self: Arc<Self>, rs: Arc<RequestState>, addr: &Addr) -> bool {
        let Err(e) = Arc::clone(&self).get_spec(rs.clone(), addr).await else {
            return false;
        };
        if !matches!(blame(addr, &e).0, Culprit::File(_)) {
            return false;
        }
        drop(surface_top(true, &rs, classify_failure(&rs, addr, e)));
        true
    }

    /// Public, tracked. Records `parent → addr` in `dep_dag` and updates `parent`
    /// before delegating to the memoizer. External callers use this.
    ///
    /// Internal callers that have already done their own cycle tracking + parent
    /// update must call `get_spec_no_track` instead.
    pub async fn get_spec(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<EngineTargetSpec>> {
        rs.track_dep(addr).map_err(anyhow::Error::new)?;
        let rs = rs.with_parent(addr.clone());
        self.get_spec_no_track(rs, addr).await
    }

    pub async fn get_spec_no_track(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<EngineTargetSpec>> {
        rs.data
            .mem_spec
            .once(
                AddrKey(addr.clone()),
                enclose!((self => engine, rs, addr) move || async move {
                    engine.get_spec_inner(&rs, &addr).await
                }),
            )
            .await
            .map_err(|arc| {
                // Preserve typed errors so callers can downcast_ref to them even when
                // the Arc is shared across concurrent memoizer waiters.
                // Reconstruct TargetNotFoundError here (rather than via the chain wrapper)
                // because callers in deeper code use `e.downcast_ref::<TargetNotFoundError>()`
                // at the top level.
                if arc.downcast_ref::<TargetNotFoundError>().is_some() {
                    TargetNotFoundError { addr: addr.clone() }.into()
                } else {
                    unwrap_arc_err(arc)
                }
            })
    }

    /// Probe every registered provider for every parent package of `pkg`, accumulating
    /// the returned `State`s. Mirrors the Go `ProbeSegments` flow.
    ///
    /// Outer memoize per `pkg` (so repeat callers within a request share the result),
    /// inner memoize per `(provider_name, probe_pkg)` so a given provider is probed at
    /// most once per package per request.
    /// One provider's probe of one package, memoized per request.
    ///
    /// The only place a `mem_probe_inner` cell is filled — `probe_segments` and
    /// `states_under` both come through here — so a cell's value, and the
    /// error a keep-going walk groups by provider, never depend on which
    /// caller got there first.
    pub(crate) async fn probe_one(
        rs: &Arc<RequestState>,
        provider: &Arc<crate::engine::engine::Provider>,
        pkg: &PkgBuf,
    ) -> anyhow::Result<Arc<Vec<State>>> {
        rs.data
            .mem_probe_inner
            .once(
                (provider.name.clone(), pkg.clone()),
                enclose!((provider, rs, pkg) move || async move {
                    let res = provider
                        .provider
                        .probe(
                            ProbeRequest {
                                request_id: rs.request_id().to_string(),
                                package: pkg.clone(),
                            },
                            rs.ctoken(),
                        )
                        .await
                        // Built on failure only: a healthy walk probes every
                        // (provider, package) pair.
                        .map_err(|e| {
                            e.context(InProvider {
                                provider: provider.name.clone(),
                                what: format!("probing package `//{pkg}`"),
                                target: None,
                            })
                        })?;
                    Ok(Arc::new(res.states))
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }

    pub async fn probe_segments(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        pkg: &PkgBuf,
    ) -> anyhow::Result<Arc<Vec<State>>> {
        // Single chokepoint for every provider-dispatch path (get/probe/list all
        // route through here), so the function registry is sealed before any
        // BUILD eval reads it — and so the codegen index is open before any
        // BUILD eval looks it up.
        self.seal_functions();
        self.open_codegen_index(rs).await?;
        rs.data
            .mem_probe
            .once(
                pkg.clone(),
                enclose!((self => engine, rs, pkg) move || async move {
                    let mut acc: Vec<State> = Vec::new();
                    for probe_pkg in pkg.parent_packages() {
                        for provider in engine.providers.iter() {
                            let inner = Self::probe_one(&rs, provider, &probe_pkg).await?;
                            acc.extend(inner.iter().cloned());
                        }
                    }
                    Ok(Arc::new(acc))
                }),
            )
            .await
            .map_err(unwrap_arc_err)
    }

    async fn get_spec_inner(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<EngineTargetSpec>> {
        let states = Arc::clone(&self).probe_segments(rs, &addr.package).await?;
        // A provider whose `get()` cycles doesn't preclude a later provider
        // resolving the same addr acyclically (e.g. the go provider over-claims a
        // buildfile codegen target in a Go package dir and drags `go list` into a
        // cycle; the buildfile provider resolves it cleanly). Skip the cyclic
        // provider and keep going; surface the cycle only if NO provider succeeds
        // — never deadlock, never silently drop a resolvable target.
        let mut pending_cycle: Option<anyhow::Error> = None;
        for provider in self.providers.iter() {
            let executor: Arc<dyn ProviderExecutor> = Arc::new(EngineProviderExecutor::for_get(
                Arc::downgrade(&self),
                Arc::clone(rs),
                Arc::clone(provider),
            ));

            let (spec, meta) = match provider
                .provider
                .get(
                    GetRequest {
                        request_id: rs.request_id().to_string(),
                        addr: addr.clone(),
                        states: states
                            .iter()
                            .filter(|s| s.provider == provider.name)
                            .cloned()
                            .collect(),
                        executor: Arc::clone(&executor),
                    },
                    rs.ctoken(),
                )
                .await
            {
                Ok(GetResponse { target_spec, meta }) => (target_spec, meta),
                Err(GetError::NotFound) => continue,
                // Return e directly (not bail!(e)) to preserve typed-error downcast
                // through the anyhow::Error chain — required for CycleError handling.
                Err(GetError::Other(e)) => {
                    if downcast_chain_ref::<CycleError>(&e).is_some() {
                        pending_cycle = Some(e);
                        continue;
                    }
                    // Attach the target so the failure is traceable even in
                    // non-tui output, where the addr isn't otherwise shown. The
                    // context wraps but preserves the chain, so downstream typed
                    // downcasts still work. Typed, so a keep-going walk can say
                    // which provider's `get` failed: past the plugin boundary
                    // the cause itself is a flattened string.
                    return Err(e.context(InProvider {
                        provider: provider.name.clone(),
                        what: format!("resolving target `{addr}`"),
                        target: Some(addr.clone()),
                    }));
                }
            };
            // Every provider's spec, not only a BUILD file's `target()`: a
            // cdylib provider never runs that check, and a name is a directory
            // of the cache (`__target_<name>`), where a `/` nests one target
            // inside another and `x/../../../y` climbs out of `<home>/cache`.
            if let Err(e) = hmodel::htaddr::check_name(&spec.addr.name) {
                return Err(e.context(InProvider {
                    provider: provider.name.clone(),
                    what: format!("resolving target `{addr}`"),
                    target: Some(addr.clone()),
                }));
            }
            // Every target's args checked against its params and its
            // provider's address args; for one that declares params,
            // `${param:…}` substituted (I4). One without is moved through
            // untouched.
            // The schema lookup is the deferred walk's (`deferred_refs`).
            // With no driver by that name no option is deferrable, so any
            // refusal past the lookup is the unknown driver's, said as such.
            let mut no_driver = None;
            let spec = crate::engine::params::apply(
                spec,
                meta.as_deref(),
                &provider.name,
                &provider.address_args,
                |driver| {
                    let schema = self.drivers_by_name.get(driver).map(|d| d.driver.schema());
                    if schema.is_none() {
                        no_driver = Some(driver.to_owned());
                    }
                    schema
                },
            )
            .map_err(|e| match no_driver.take() {
                Some(driver) => self.driver_not_found(&driver),
                None => crate::engine::params::refused(e),
            })?;

            return anyhow::Ok(Arc::new(EngineTargetSpec {
                spec: Arc::new(spec),
                meta,
                provider: provider.name.clone(),
            }));
        }

        // No provider produced a spec. If one cycled, that's the meaningful
        // failure (hard fail, loud); otherwise the addr is genuinely unknown.
        if let Some(e) = pending_cycle {
            return Err(e);
        }
        Err(TargetNotFoundError { addr: addr.clone() }.into())
    }
}

/// D13: refuses a parsed def whose dep names group expansion could not read
/// one way. Only a transparent def may name its deps ([`Input::dep_name`]),
/// and then every dep, so `|x` on it has one meaning; its names are its
/// inputs' distinct names ([`dep_names`](crate::engine::group_select::dep_names)).
/// Enforced here rather than left to the group driver, since any driver can
/// return a transparent def.
///
/// Runs on the driver's inputs alone: the engine appends deferred and
/// credential edges, unnamed, after it.
fn check_dep_names(def: &TargetDef, driver: &str) -> anyhow::Result<()> {
    let Some(named) = def.inputs.iter().find(|i| !i.dep_name.is_empty()) else {
        return Ok(());
    };
    let addr = &def.addr;
    if !def.transparent {
        anyhow::bail!(
            "{addr}: driver {driver} named the dep {} \"{}\", but only a transparent def may \
             name its deps",
            named.r#ref,
            named.dep_name,
        );
    }
    if let Some(unnamed) = def.inputs.iter().find(|i| i.dep_name.is_empty()) {
        anyhow::bail!(
            "{addr}: driver {driver} returned a transparent def that mixes named and unnamed deps \
             ({} is unnamed, the def declares [{}]); name every dep or none",
            unnamed.r#ref,
            crate::engine::group_select::dep_names(def).join(", "),
        );
    }
    Ok(())
}

#[cfg(test)]
mod dep_name_check_tests {
    use super::check_dep_names;
    use crate::engine::driver::TargetAddr;
    use crate::engine::driver::targetdef::{Input, InputMode, TargetDef};
    use hmodel::htpkg::PkgBuf;

    fn dep(addr: &str, name: &str) -> Input {
        let mut i = Input::standard(
            TargetAddr::parse(addr, &PkgBuf::from("")).expect("addr"),
            InputMode::Standard,
            String::new(),
            Default::default(),
        );
        i.dep_name = name.to_owned();
        i
    }

    fn def(transparent: bool, inputs: Vec<Input>) -> TargetDef {
        TargetDef {
            addr: hmodel::htaddr::parse_addr("//p:G").expect("addr"),
            transparent,
            inputs,
            ..Default::default()
        }
    }

    fn refusal(d: &TargetDef, driver: &str) -> String {
        check_dep_names(d, driver).expect_err("refused").to_string()
    }

    /// A transparent def names every dep or none; the mixed refusal lists
    /// the names its deps carry, sorted, each once.
    #[test]
    fn transparent_mixed_dep_names_refused() {
        let err = refusal(
            &def(
                true,
                vec![
                    dep("//p:a", "lib"),
                    dep("//p:b", ""),
                    dep("//p:c", "data"),
                    dep("//p:d", "lib"),
                ],
            ),
            "group",
        );
        assert!(err.contains("//p:G"), "{err}");
        assert!(err.contains("mixes named and unnamed"), "{err}");
        assert!(
            err.contains("//p:b") && err.contains("[data, lib]"),
            "{err}"
        );

        let all_named = def(true, vec![dep("//p:b", "lib"), dep("//p:a", "data")]);
        check_dep_names(&all_named, "group").expect("all named");
        let none_named = def(true, vec![dep("//p:a", ""), dep("//p:b", "")]);
        check_dep_names(&none_named, "group").expect("none named");
        check_dep_names(&def(true, vec![]), "group").expect("no deps");
    }

    /// A name is refused on any def that is not transparent. The check sees
    /// the driver's inputs only: the engine appends its unnamed deferred and
    /// credential edges after it (`get_def_inner`), so a named transparent
    /// def plus those is not taken for mixed.
    #[test]
    fn dep_name_only_on_transparent_defs() {
        let err = refusal(&def(false, vec![dep("//p:a", "lib")]), "exec");
        assert!(err.contains("only a transparent def"), "{err}");
        assert!(err.contains("exec") && err.contains("\"lib\""), "{err}");
        check_dep_names(&def(false, vec![dep("//p:a", "")]), "exec").expect("unnamed is fine");

        // What the engine appends after the check: an unnamed edge would read
        // as mixed, which is why the check runs before it.
        let mut parsed = def(true, vec![dep("//p:a", "lib")]);
        check_dep_names(&parsed, "group").expect("named transparent def");
        parsed.inputs.push(dep("//p:read", ""));
        assert!(check_dep_names(&parsed, "group").is_err());
    }
}

/// Stamp `_origin = dest.frozen_hash_str()` (and, when known, `exclude_provider =
/// dest_provider`) onto any input whose ref points at a query target.
///
/// `_origin` makes each requesting target get its own per-dest variant of the
/// query addr so distinct `mem_spec` cells are computed per dest — the
/// engine-level cycle detector then trips per dest instead of poisoning a
/// shared cell.
///
/// `exclude_provider` ensures the query resolution skips the dest's own
/// provider when iterating candidates. Without it, a provider-emitted target
/// carrying a query input would force the engine to re-iterate the same
/// provider's `list(pkg)` during query resolution, dragging unrelated targets'
/// spec computations into the call stack and opening the door to same-task
/// memoizer re-entrance deadlocks (see `pluginquery::PACKAGE`). User-supplied
/// `exclude_provider` values are not overwritten.
///
/// Hash stability: `def.hash` already covers `def.addr` and these stamps are
/// pure functions of `def.addr` + `dest_provider`. Same dest ⇒ same stamp;
/// different dests live in distinct `mem_def` cells already keyed by addr.
/// No re-hash.
fn rewrite_query_inputs(
    mut def: crate::engine::driver::targetdef::TargetDef,
    dest: &Addr,
    dest_provider: &str,
) -> crate::engine::driver::targetdef::TargetDef {
    // Hashed on the first query input: almost no target has one.
    let mut origin: Option<String> = None;
    for input in &mut def.inputs {
        let r = &input.r#ref.r#ref;
        if r.package.as_str() == hplugin_query::pluginquery::PACKAGE {
            // Frozen: `_origin` is an arg of a dep's address, which reaches
            // the def hash.
            let origin = origin.get_or_insert_with(|| dest.frozen_hash_str());
            let mut args = r.args.clone();
            args.insert(
                hplugin_query::pluginquery::ORIGIN_ARG.to_string(),
                origin.clone(),
            );
            if !dest_provider.is_empty()
                && !args.contains_key(hplugin_query::pluginquery::EXCLUDE_PROVIDER_ARG)
            {
                args.insert(
                    hplugin_query::pluginquery::EXCLUDE_PROVIDER_ARG.to_string(),
                    dest_provider.to_string(),
                );
            }
            input.r#ref.r#ref = Addr::new(r.package.clone(), r.name.clone(), args);
        }
    }
    def
}

#[cfg(test)]
mod frozen_diff_tests {
    use super::push_unified_diff;
    use hcore::failure::{DiffLine, DiffOp, FrozenDiff};

    /// Each line carries the op the diff gave it, whatever its text looks
    /// like: a removed `-- x` and an added `++ y` are a removal and an
    /// addition, not file headers. A missing final newline is a note.
    #[test]
    fn lines_carry_their_op_from_the_diff() {
        let mut out = FrozenDiff::default();
        push_unified_diff(&mut out, "p/f.sql", "keep\n-- x\nend\n", "keep\n++ y\nend");
        let l = |op, text: &str| DiffLine::new(op, text);
        assert_eq!(
            out.lines,
            [
                l(DiffOp::Header, "--- a/p/f.sql"),
                l(DiffOp::Header, "+++ b/p/f.sql"),
                l(DiffOp::Header, "@@ -1,3 +1,3 @@"),
                l(DiffOp::Context, " keep"),
                l(DiffOp::Removed, "--- x"),
                l(DiffOp::Removed, "-end"),
                l(DiffOp::Added, "+++ y"),
                l(DiffOp::Added, "+end"),
                l(DiffOp::Note, "\\ No newline at end of file"),
            ]
        );
        // The text is the unified diff `similar` renders.
        let rendered = similar::TextDiff::from_lines("keep\n-- x\nend\n", "keep\n++ y\nend")
            .unified_diff()
            .header("a/p/f.sql", "b/p/f.sql")
            .to_string();
        assert_eq!(out.to_string(), rendered);
    }
}

/// [`failure_fate`]'s rule order (D1.c) and the D1.b adversarial table, on
/// chains built the way the engine's sites build them (`MissingDep::wrap_or`
/// with an `InputDefFailed` fallback, one memoizer level per `get_def`).
///
/// Below every non-test item, as the file's other test modules are:
/// `tests/root/cache_tier_gate.rs` reads a file's production code as what
/// comes before its first `#[cfg(test)] mod`.
#[cfg(test)]
mod failure_fate_tests {
    use super::*;
    use hcore::hmemoizer::unwrap_arc_err;

    fn a(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    fn not_found(dep: &str) -> anyhow::Error {
        TargetNotFoundError { addr: a(dep) }.into()
    }

    /// What `input_defs` makes of `e`, the def failure of `input` declared
    /// by `declarer` under `origin`.
    fn at_input(
        e: anyhow::Error,
        input: &str,
        declarer: &str,
        origin: &'static str,
    ) -> anyhow::Error {
        let (input, declarer) = (a(input), a(declarer));
        MissingDep::wrap_or(
            e,
            &input,
            &declarer,
            || Some(origin),
            |_| None,
            |e| {
                e.context(InputDefFailed {
                    input: input.clone(),
                    declarer: declarer.clone(),
                    origin_id: origin.to_owned(),
                })
            },
        )
    }

    /// `e` handed back through a memoizer cell another waiter also holds.
    fn shared(e: anyhow::Error) -> (anyhow::Error, Arc<anyhow::Error>) {
        let arc = Arc::new(e);
        let other = Arc::clone(&arc);
        (unwrap_arc_err(arc), other)
    }

    fn broken_file(file: &str) -> anyhow::Error {
        anyhow::anyhow!("fail: boom").context(FileEvalFailed {
            file: Arc::from(file),
        })
    }

    #[track_caller]
    fn blamed(addr: &str, e: &anyhow::Error) -> (Culprit, Addr) {
        match failure_fate(&a(addr), e) {
            FailureFate::Blame { culprit, entry } => (culprit, entry),
            FailureFate::Propagate => panic!("propagated: {e:#}"),
            FailureFate::Cancelled => panic!("cancelled: {e:#}"),
            FailureFate::Upstream(root) => panic!("upstream of {root}: {e:#}"),
            FailureFate::Shell(_) => panic!("shell: {e:#}"),
            FailureFate::Each { culprit, .. } => panic!("each, led by {culprit}: {e:#}"),
        }
    }

    #[track_caller]
    fn blames_target(addr: &str, e: &anyhow::Error, culprit: &str) {
        let (c, entry) = blamed(addr, e);
        assert_eq!(c, Culprit::Target(a(culprit)), "{e:#}");
        assert_eq!(entry, a(culprit), "{e:#}");
    }

    // --- D1.b: who a not-found blames ---------------------------------------

    /// `//c:y` declares `//d:missing`; `d/BUILD` evaluates.
    #[test]
    fn d1b_attribution_declarer_of_missing_dep() {
        let e = at_input(not_found("//d:missing"), "//d:missing", "//c:y", "deps");
        let e = at_input(e, "//c:y", "//b:x", "deps");
        let e = at_input(e, "//b:x", "//a:root", "deps");
        blames_target("//a:root", &e, "//c:y");
        let m = downcast_chain_ref::<MissingDep>(&e).expect("a MissingDep");
        assert_eq!(m.dep, a("//d:missing"));
    }

    /// `//c:y` → `//d:t`, which declares `//e:missing`: `//d:t`.
    #[test]
    fn d1b_attribution_deeper_declarer() {
        let e = at_input(not_found("//e:missing"), "//e:missing", "//d:t", "deps");
        let e = at_input(e, "//d:t", "//c:y", "deps");
        blames_target("//c:y", &e, "//d:t");
    }

    /// The same, `//d:t`'s failure reaching `//c:y` through a memoizer cell
    /// shared with another waiter (`SharedAnyhow`): still `//d:t`.
    #[test]
    fn d1b_attribution_shared_anyhow_flattened() {
        let e = at_input(not_found("//e:missing"), "//e:missing", "//d:t", "deps");
        let (e, _other) = shared(e);
        let e = at_input(e, "//d:t", "//c:y", "deps");
        let (e, _other2) = shared(e);
        blames_target("//c:y", &e, "//d:t");
    }

    /// `//c:y` declares `//p:ab`; the not-found raised deeper names `//p:a`
    /// (declared by `//p:ab`): never `//c:y`.
    #[test]
    fn d1b_attribution_near_miss_name() {
        let e = at_input(not_found("//p:a"), "//p:a", "//p:ab", "deps");
        let e = at_input(e, "//p:ab", "//c:y", "deps");
        blames_target("//c:y", &e, "//p:ab");
        // A not-found of `//p:a` is not one of `//p:ab`, even with no
        // declarer of its own on the chain.
        let e = at_input(not_found("//p:a"), "//p:ab", "//c:y", "deps");
        assert!(downcast_chain_ref::<MissingDep>(&e).is_none(), "{e:#}");
        blames_target("//c:y", &e, "//p:ab");
    }

    /// `//c:y` → `//d:t`; `d/BUILD` does not evaluate: the file, entered
    /// through `//d:t`.
    #[test]
    fn d1b_attribution_broken_file() {
        let e =
            hplugin::diagnostic::with_stage(broken_file("d/BUILD"), Boundary::GetSpec, &a("//d:t"));
        let e = at_input(e, "//d:t", "//c:y", "deps");
        let (e, _other) = shared(e);
        let e = at_input(e, "//c:y", "//a:x", "deps");
        let (c, entry) = blamed("//a:x", &e);
        assert_eq!(c, Culprit::File(Arc::from("d/BUILD")), "{e:#}");
        assert_eq!(entry, a("//d:t"), "{e:#}");
    }

    /// `//a:x` → group `//g:grp`, whose member `//d:missing` is missing:
    /// the group, which named it.
    #[test]
    fn d1b_attribution_group_member() {
        let e = at_input(not_found("//d:missing"), "//d:missing", "//g:grp", "dep||0");
        let e = at_input(e, "//g:grp", "//a:x", "deps");
        blames_target("//a:x", &e, "//g:grp");
    }

    /// `//c:y` declares `//d:t|out` and `//d:t` is missing: `//c:y`, the ref
    /// compared without its output group.
    #[test]
    fn d1b_attribution_output_group() {
        let r = crate::engine::driver::TargetAddr::parse("//d:t|out", &a("//c:y").package)
            .expect("ref");
        let e = at_input(not_found("//d:t"), &r.r#ref.format(), "//c:y", "deps");
        let e = at_input(e, "//c:y", "//a:x", "deps");
        blames_target("//a:x", &e, "//c:y");
    }

    /// `${read://p:missing}` in `//c:y`: `//c:y`, under `${read://}`.
    #[test]
    fn d1b_attribution_read_producer() {
        let e = at_input(
            not_found("//p:missing"),
            "//p:missing",
            "//c:y",
            "${read://}",
        );
        let e = at_input(e, "//c:y", "//a:x", "deps");
        blames_target("//a:x", &e, "//c:y");
        let m = downcast_chain_ref::<MissingDep>(&e).expect("a MissingDep");
        assert_eq!(m.option, Some("${read://}"));
    }

    /// A `CancelledError` and a not-found in one `MultiError`: the not-found
    /// is the failure (U39, an error is a cancel only if every member is),
    /// blamed on its declarer; the stop is no culprit.
    #[test]
    fn d1b_attribution_cancel_and_not_found() {
        let missing = at_input(not_found("//d:missing"), "//d:missing", "//c:y", "deps");
        let e: anyhow::Error = MultiError(vec![anyhow::Error::new(CancelledError), missing]).into();
        blames_target("//c:y", &e, "//c:y");
    }

    /// A stop beside a marker: the marker's root, as if the stop were not
    /// there (U39).
    #[test]
    fn failure_fate_cancel_beside_a_marker_is_upstream() {
        let root = Culprit::Target(a("//d:t"));
        let marker = at_input(
            UpstreamFailed { root: root.clone() }.into(),
            "//d:t",
            "//c:y",
            "deps",
        );
        let e: anyhow::Error = MultiError(vec![anyhow::Error::new(CancelledError), marker]).into();
        match failure_fate(&a("//c:y"), &e) {
            FailureFate::Upstream(r) => assert_eq!(r, root),
            _ => panic!("not upstream: {e:#}"),
        }
    }

    /// A run the stop ended keeps its own error under a
    /// `.context(CancelledError)`: still a stop, on its own or as every
    /// member of an aggregate.
    #[test]
    fn failure_fate_cancel_as_a_context_is_a_stop() {
        let stopped = || anyhow::anyhow!("boom").context(CancelledError);
        assert!(
            matches!(
                failure_fate(&a("//c:y"), &stopped()),
                FailureFate::Propagate
            ),
            "{:#}",
            stopped()
        );
        let e: anyhow::Error = MultiError(vec![
            stopped(),
            shared(stopped()).0,
            anyhow::Error::new(CancelledError),
        ])
        .into();
        assert!(
            matches!(failure_fate(&a("//c:y"), &e), FailureFate::Cancelled),
            "{e:#}"
        );
    }

    /// Two shared failures blaming two culprits beside a stop: each is
    /// recorded against its own culprit and the stop against none, so the
    /// stop never reads as a failure.
    #[test]
    fn failure_fate_each_leaves_a_stop_out() {
        let one = at_input(not_found("//d:missing"), "//d:missing", "//c:y", "deps");
        let two = at_input(
            anyhow::anyhow!("exit 1").context("run"),
            "//e:t",
            "//c:y",
            "deps",
        );
        let e: anyhow::Error = MultiError(vec![
            shared(anyhow::Error::new(CancelledError)).0,
            shared(one).0,
            shared(two).0,
        ])
        .into();
        match failure_fate(&a("//c:y"), &e) {
            FailureFate::Each { members, .. } => {
                assert_eq!(unrecorded(members).count(), 2, "{e:#}");
            }
            _ => panic!("not each: {e:#}"),
        }
    }

    // --- D1.c rule order ----------------------------------------------------

    /// A stop on the chain is propagated, whatever blame sits above it.
    #[test]
    fn failure_fate_top_level_cancel_propagates() {
        let e = at_input(anyhow::Error::new(CancelledError), "//d:t", "//c:y", "deps");
        let e = e.context(MissingDep {
            dep: a("//d:t"),
            declarer: a("//c:y"),
            option: Some("deps"),
            at: None,
        });
        assert!(
            matches!(failure_fate(&a("//c:y"), &e), FailureFate::Propagate),
            "{e:#}"
        );
    }

    /// Every member a stop: a cancellation, never `UpstreamFailed` naming
    /// this target (RUN-22).
    #[test]
    fn failure_fate_all_cancelled_multi_is_cancelled() {
        let e: anyhow::Error = MultiError(vec![
            anyhow::Error::new(CancelledError),
            anyhow::Error::new(CancelledError).context("meta: //d:t"),
        ])
        .into();
        assert!(
            matches!(failure_fate(&a("//c:y"), &e), FailureFate::Cancelled),
            "{e:#}"
        );
    }

    /// A cycle is structural: propagated, even under an input frame.
    #[test]
    fn failure_fate_cycle_under_input_def_propagates() {
        let cycle: anyhow::Error = CycleError {
            path: vec![a("//c:y"), a("//d:t"), a("//c:y")],
        }
        .into();
        let e = at_input(cycle, "//d:t", "//c:y", "deps");
        assert!(
            matches!(failure_fate(&a("//c:y"), &e), FailureFate::Propagate),
            "{e:#}"
        );
    }

    /// A cycle in one member of an aggregate, shared or not, beside another
    /// failing input: still a cycle, never regrouped into culprits.
    #[test]
    fn failure_fate_cycle_in_an_aggregate_propagates() {
        for share in [false, true] {
            let cycle: anyhow::Error = CycleError {
                path: vec![a("//d:t"), a("//c:y")],
            }
            .into();
            let cycle = at_input(cycle, "//d:t", "//c:y", "deps");
            let other = at_input(not_found("//e:missing"), "//e:missing", "//c:y", "deps");
            let (cycle, other) = if share {
                (shared(cycle).0, shared(other).0)
            } else {
                (cycle, other)
            };
            let e: anyhow::Error = MultiError(vec![other, cycle]).into();
            assert!(
                matches!(failure_fate(&a("//c:y"), &e), FailureFate::Propagate),
                "shared {share}: {e:#}"
            );
        }
    }

    /// `top_cycle` finds a cycle as `failure_fate` does, through an
    /// aggregate's shared members, and a stop is a stop only when it is
    /// all the error is (U39): a cycle beside a cancel is the requested
    /// target's to record, a cancelled cycle is not. `the_cycle` keeps the
    /// cycle's member alone, out of nested aggregates.
    #[test]
    fn top_cycle_finds_a_cycle_in_an_aggregate() {
        let cycle = || -> anyhow::Error {
            at_input(
                CycleError {
                    path: vec![a("//d:t"), a("//c:y")],
                }
                .into(),
                "//d:t",
                "//c:y",
                "deps",
            )
        };
        let other = || at_input(not_found("//e:missing"), "//e:missing", "//c:y", "deps");
        let stop = || anyhow::Error::new(CancelledError);

        let beside: anyhow::Error = MultiError(vec![other(), shared(cycle()).0]).into();
        assert!(top_cycle(true, &beside), "{beside:#}");
        assert!(!top_cycle(false, &beside), "only at the top");
        let with_stop: anyhow::Error = MultiError(vec![stop(), cycle()]).into();
        assert!(top_cycle(true, &with_stop), "{with_stop:#}");
        assert!(!top_cycle(true, &cycle().context(CancelledError)));
        assert!(!top_cycle(true, &other()));

        let nested: anyhow::Error = MultiError(vec![
            other(),
            shared(MultiError(vec![stop(), cycle()]).into()).0,
        ])
        .into();
        let alone = the_cycle(&nested);
        assert!(
            alone.downcast_ref::<MultiError>().is_none()
                && downcast_chain_ref::<CycleError>(alone).is_some(),
            "{alone:#}"
        );
        let none: anyhow::Error = MultiError(vec![other(), stop()]).into();
        assert!(std::ptr::eq(the_cycle(&none), &none), "no cycle: itself");
    }

    /// A marker is collateral: its root, never this target, never recorded.
    #[test]
    fn failure_fate_marker_is_upstream() {
        let root = Culprit::File(Arc::from("d/BUILD"));
        let e = at_input(
            UpstreamFailed { root: root.clone() }.into(),
            "//c:y",
            "//b:x",
            "deps",
        );
        match failure_fate(&a("//b:x"), &e) {
            FailureFate::Upstream(r) => assert_eq!(r, root),
            _ => panic!("not upstream: {e:#}"),
        }
    }

    /// A requested target in a broken file: the file, entered through the
    /// target itself.
    #[test]
    fn failure_fate_file_eval_on_own_spec_blames_file() {
        let e = broken_file("d/BUILD").context("get spec");
        let (c, entry) = blamed("//d:t", &e);
        assert_eq!(c, Culprit::File(Arc::from("d/BUILD")), "{e:#}");
        assert_eq!(entry, a("//d:t"));
    }

    /// One broken file reached through two of its targets, shared or not:
    /// one culprit, entered through the first member, never `Each` (whose
    /// regrouping of the two met this aggregate again, without end).
    #[test]
    fn failure_fate_one_file_two_entries_blames_the_file() {
        for share in [false, true] {
            let member = |input: &str, declarer: &str| {
                let e = at_input(broken_file("e/BUILD"), input, declarer, "deps");
                if share { shared(e).0 } else { e }
            };
            let e: anyhow::Error =
                MultiError(vec![member("//e:a", "//d:x"), member("//e:b", "//d:y")]).into();
            let (c, entry) = blamed("//top:t", &e);
            assert_eq!(
                c,
                Culprit::File(Arc::from("e/BUILD")),
                "shared {share}: {e:#}"
            );
            assert_eq!(entry, a("//e:a"), "shared {share}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;

    /// The parent vanishing between its creation and the write (another
    /// write-back removing it as emptied) costs one retry, not the build.
    #[test]
    fn create_in_dir_recreates_a_parent_removed_before_the_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("nm/pkg/index.js");
        let mut raced = false;
        create_in_dir(&dest, || {
            if !raced {
                raced = true;
                std::fs::remove_dir(dest.parent().expect("parent"))?;
            }
            std::fs::write(&dest, "x")
        })
        .expect("retried");
        assert_eq!(std::fs::read_to_string(&dest).expect("written"), "x");
    }

    /// A second miss is an error, not a loop.
    #[test]
    fn create_in_dir_fails_when_the_parent_is_removed_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("nm/pkg/index.js");
        let err = create_in_dir(&dest, || {
            std::fs::remove_dir(dest.parent().expect("parent"))?;
            std::fs::write(&dest, "x")
        })
        .expect_err("gives up");
        assert!(
            err.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "{err:#}"
        );
    }
    use crate::engine::provider::{
        ConfigRequest, ConfigResponse, ListPackageResponse, ListPackagesRequest, ListResponse,
        ProbeRequest, ProbeResponse,
    };
    use crate::engine::request_state::ShellTarget;
    use crate::engine::result_lock::{LockBackend, ResultLock};
    use futures::future::BoxFuture;
    use hcore::hasync::{Cancellable, StdCancellationToken};
    use hmodel::htmatcher::Matcher;
    use hmodel::htpkg::PkgBuf;
    use std::collections::BTreeMap;
    use std::sync::Arc as SArc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn write_back_hints_say_what_other_checkouts_see() {
        assert_eq!(
            write_back_hints("//p:gen", 2, false),
            [
                "2 files written by //p:gen are not in the heph section of .gitignore; until \
              heph tool codegen gitignore runs, other checkouts and CI will treat them as \
              source."
            ]
        );
        let both = write_back_hints("//p:gen", 1, true);
        assert_eq!(both.len(), 2, "{both:?}");
        assert!(
            both.first()
                .is_some_and(|m| m.starts_with("1 file written by //p:gen is not")),
            "{both:?}"
        );
        assert!(write_back_hints("//p:gen", 0, false).is_empty());
    }

    fn file_output(
        source_path: &str,
        out_path: &str,
        passthrough: bool,
        hashout: &str,
    ) -> outputartifact::OutputArtifact {
        outputartifact::OutputArtifact {
            group: "out".to_string(),
            name: "f".to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::File(outputartifact::ContentFile {
                source_path: source_path.to_string(),
                out_path: out_path.to_string(),
                x: false,
                passthrough,
            }),
            hashout: hashout.to_string(),
        }
    }

    /// Passthrough is gated two ways: only on the uncached (`tmp`) path, and only
    /// for a producer-flagged `Content::File`. A cacheable revision, an unflagged
    /// file, or any non-file content is never a passthrough — it must be packed.
    #[test]
    fn is_passthrough_gates_on_tmp_and_producer_flag() {
        let flagged = file_output("/ws/go.mod", "go.mod", true, "h").content;
        let unflagged = file_output("/ws/go.mod", "go.mod", false, "h").content;
        let raw = outputartifact::Content::Raw(outputartifact::ContentRaw {
            data: vec![1, 2, 3],
            path: "x".to_string(),
            x: false,
        });

        assert!(is_passthrough(true, &flagged), "tmp + flagged file");
        assert!(!is_passthrough(false, &flagged), "cacheable must pack");
        assert!(
            !is_passthrough(true, &unflagged),
            "unflagged file must pack"
        );
        assert!(!is_passthrough(true, &raw), "non-file must pack");
    }

    /// A passthrough `ResultArtifact` is the raw `OutputArtifact` as `Content`: it
    /// never becomes a `CacheArtifact`, carries no cache blob, and `walk()` yields
    /// the single source file at its `out_path`, read directly from the durable
    /// `source_path`. `seekable_reader`/`file_path` stay `None` so the FUSE
    /// tar-index path is bypassed and consumers materialize via generic unpack.
    #[tokio::test]
    async fn passthrough_result_artifact_reads_source_without_cache() {
        let dir = tempdir().expect("tempdir");
        let source_path = dir.path().join("go.mod");
        std::fs::write(&source_path, b"module example\n").expect("write");

        let hashout = hwalk::file_hashout(&source_path, false).expect("hash");
        let oa = file_output(
            source_path.to_str().expect("utf8"),
            "mgmt/go/go.mod",
            true,
            &hashout,
        );
        let ra = ResultArtifact::passthrough(oa);

        assert_eq!(ra.group, "out");
        assert_eq!(ra.r#type, ManifestArtifactType::Output);
        // No cache backing: a passthrough exposes neither a seekable tar nor a
        // cache file path.
        assert!(ra.content.seekable_reader().expect("seekable").is_none());
        assert!(ra.content.file_path().is_none());

        let mut walk = ra.content.walk().expect("walk");
        let entry = walk.next().expect("one entry").expect("ok");
        assert!(walk.next().is_none(), "single file");
        assert_eq!(entry.path, std::path::PathBuf::from("mgmt/go/go.mod"));
        let WalkEntryKind::File { mut data, .. } = entry.kind else {
            panic!("expected file entry");
        };
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut data, &mut buf).expect("read");
        assert_eq!(buf, b"module example\n");
    }

    /// A passthrough file is referenced by path and read live, never snapshotted
    /// into the cache. If the workspace file is modified between hashing and
    /// consume, its content no longer matches the recorded `hashout` — which is
    /// folded into the cache key — so reading it to EOF must fail explicitly
    /// rather than silently feed divergent bytes into a downstream cache entry.
    #[tokio::test]
    async fn passthrough_read_fails_when_source_modified_after_hashing() {
        let dir = tempdir().expect("tempdir");
        let source_path = dir.path().join("go.mod");
        std::fs::write(&source_path, b"module example\n").expect("write");

        // Hash recorded at input-hashing time.
        let hashout = hwalk::file_hashout(&source_path, false).expect("hash");

        // File mutated after hashing, before the consumer reads it.
        std::fs::write(&source_path, b"module tampered\n").expect("rewrite");

        let oa = file_output(
            source_path.to_str().expect("utf8"),
            "mgmt/go/go.mod",
            true,
            &hashout,
        );
        let ra = ResultArtifact::passthrough(oa);

        let mut walk = ra.content.walk().expect("walk");
        let entry = walk.next().expect("one entry").expect("ok");
        let WalkEntryKind::File { mut data, .. } = entry.kind else {
            panic!("expected file entry");
        };
        let mut buf = Vec::new();
        let err = std::io::Read::read_to_end(&mut data, &mut buf)
            .expect_err("modified source must fail the read");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let msg = err.to_string();
        assert!(msg.contains("modified after it was hashed"), "msg: {msg}");
        assert!(msg.contains("go.mod"), "msg names the file: {msg}");
    }

    /// An `fs` source file (`fs:file` or a glob entry) records its hashout bound
    /// to its `out_path` ([`hwalk::fs_entry_hashout`]), not the bare content
    /// hash. The verifier must accept that form for unmodified bytes and still
    /// reject it once the file changes after hashing — and must not accept it
    /// bound to another path.
    #[tokio::test]
    async fn passthrough_verifies_a_path_bound_fs_entry_hashout() {
        let dir = tempdir().expect("tempdir");
        let source_path = dir.path().join("a.go");
        std::fs::write(&source_path, b"package a\n").expect("write");
        let content = hwalk::file_hashout(&source_path, false).expect("hash");
        let src = source_path.to_str().expect("utf8");

        let read = |out_path: &str, expected: &str| {
            let pc = PassthroughContent {
                source_path: src.to_string(),
                out_path: out_path.to_string(),
                x: false,
                expected: expected.to_string(),
            };
            let mut sink = Vec::new();
            std::io::Read::read_to_end(&mut pc.reader().expect("reader"), &mut sink).map(|_| ())
        };

        let bound = hwalk::fs_entry_hashout("pkg/a.go", &content);
        read("pkg/a.go", &bound).expect("unmodified glob entry verifies");
        read("pkg/b.go", &bound).expect_err("bound to another path must not verify");

        std::fs::write(&source_path, b"package tampered\n").expect("rewrite");
        let err = read("pkg/a.go", &bound).expect_err("modified glob entry must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("modified after it was hashed"));
    }

    /// The verifying reader computes byte-for-byte the same digest as
    /// [`hwalk::file_hashout`], streamed over the reader's own chunks. Reading
    /// an unmodified file through the reader (with the canonical hash as
    /// `expected`) succeeds; with any other `expected` it fails.
    #[tokio::test]
    async fn passthrough_reader_matches_file_hashout() {
        let dir = tempdir().expect("tempdir");
        let source_path = dir.path().join("blob.bin");
        // Larger than the reader's chunking to exercise multiple `update`s.
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source_path, &bytes).expect("write");

        let canonical = hwalk::file_hashout(&source_path, false).expect("hash");

        let pc = |expected: &str| PassthroughContent {
            source_path: source_path.to_str().expect("utf8").to_string(),
            out_path: "blob.bin".to_string(),
            x: false,
            expected: expected.to_string(),
        };

        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut pc(&canonical).reader().expect("reader"), &mut buf)
            .expect("read");
        assert_eq!(buf, bytes, "bytes pass through unchanged");

        // Same content, wrong expected → the reader rejects at EOF.
        let mut sink = Vec::new();
        std::io::Read::read_to_end(
            &mut pc(&format!("{canonical}0")).reader().expect("reader"),
            &mut sink,
        )
        .expect_err("wrong expected hash must fail");
    }

    /// Minimal [`Content`] for guard-lifetime tests; carries no real bytes.
    struct DummyContent;
    impl Content for DummyContent {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            Ok(Box::new(std::io::empty()))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(std::iter::empty()))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok("dummy".to_string())
        }
    }

    /// A [`Content`] whose fast paths are answerable and *differ* from what the
    /// trait defaults would produce: `entry_paths` reports a name `walk` never
    /// yields, and `file_path` names a real file whose bytes `reader` refuses to
    /// serve. Standing in for a `CacheArtifact`, whose overrides are exactly
    /// these two.
    struct FastPathContent {
        path: std::path::PathBuf,
    }

    impl Content for FastPathContent {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            anyhow::bail!("must be read through file_path, not the stream")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(std::iter::once(Ok(WalkEntry {
                path: std::path::PathBuf::from("from-walk"),
                kind: WalkEntryKind::Symlink {
                    target: std::path::PathBuf::from("t"),
                },
            }))))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok("fast".to_string())
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
            Ok(vec![std::path::PathBuf::from("from-index")])
        }
        fn file_path(&self) -> Option<std::path::PathBuf> {
            Some(self.path.clone())
        }
    }

    /// `GuardedArtifact` wraps *every* cacheable result artifact, so a `Content`
    /// method it leaves to the trait default is that method's fast path switched
    /// off product-wide — the inner artifact's implementation unreachable, and
    /// nothing failing to show it. Both defaults are silent: `file_path` reports
    /// "not a file" for an on-disk cache blob (the stable-ABI seam then streams
    /// it 64 KiB at a time instead of opening it), and `entry_paths` falls back
    /// to a `walk` that reads every byte instead of the tar header scan.
    ///
    /// Asserted through `&dyn Content`, which is how every consumer sees it.
    #[tokio::test]
    async fn guarded_artifact_forwards_the_direct_open_fast_paths() {
        let dir = tempdir().expect("tempdir");
        let lock = SArc::new(ResultLock::new(LockBackend::Mem, dir.path().to_path_buf()));
        let addr = Addr::new(PkgBuf::from("pkg"), "x".to_string(), BTreeMap::new());
        let read = lock
            .read(&addr, "h", &StdCancellationToken::new())
            .await
            .expect("read");

        let blob = dir.path().join("blob.tar");
        std::fs::write(&blob, b"artifact bytes").expect("write blob");

        let guarded: Arc<dyn Content> = Arc::new(GuardedArtifact {
            inner: Arc::new(FastPathContent { path: blob.clone() }),
            _lock: SArc::new(read),
        });

        // The direct-open path reaches the consumer: it gets the cache file, not
        // `None`, and the bytes are readable without going near `reader()`.
        let path = guarded
            .file_path()
            .expect("the wrapper must not hide the artifact's on-disk path");
        assert_eq!(path, blob);
        assert_eq!(std::fs::read(&path).expect("read"), b"artifact bytes");

        // The header-scan enumeration reaches the consumer too — the walk-based
        // default would answer `from-walk`.
        assert_eq!(
            guarded.entry_paths().expect("entry_paths"),
            vec![std::path::PathBuf::from("from-index")],
            "must use the inner artifact's index, not the byte-reading walk"
        );
    }

    /// The read lock travels with the artifact, not the `EResult`: it stays held
    /// as long as *any* handle to the artifact is alive — including a handle
    /// cloned into a dependent's sandbox input (or a group target's merged
    /// result) after the producing `EResult` has dropped — and releases only when
    /// the last handle drops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_artifact_holds_read_lock_until_all_handles_drop() {
        let dir = tempdir().expect("tempdir");
        let lock = SArc::new(ResultLock::new(LockBackend::Mem, dir.path().to_path_buf()));
        let addr = Addr::new(PkgBuf::from("pkg"), "x".to_string(), BTreeMap::new());

        let read = lock
            .read(&addr, "h", &StdCancellationToken::new())
            .await
            .expect("read");
        let guarded: Arc<dyn Content> = Arc::new(GuardedArtifact {
            inner: Arc::new(DummyContent),
            _lock: Arc::new(read),
        });
        // A dependent clones the artifact handle into its own structures.
        let cloned = Arc::clone(&guarded);

        // A writer for the same revision blocks while any handle is alive.
        let lock2 = SArc::clone(&lock);
        let addr2 = addr.clone();
        let writer = tokio::spawn(async move {
            let tok = StdCancellationToken::new();
            lock2.write(&addr2, "h", &tok).await.map(|_| ())
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!writer.is_finished(), "writer blocked while artifact alive");

        // Producer's EResult drops, but the dependent still holds `cloned`.
        drop(guarded);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !writer.is_finished(),
            "still blocked: the cloned handle keeps the read lock alive"
        );

        drop(cloned);
        tokio::time::timeout(Duration::from_secs(2), writer)
            .await
            .expect("did not hang")
            .expect("join")
            .expect("writer acquires once the last artifact handle drops");
    }

    struct CountingProvider {
        name: String,
        list_calls: SArc<AtomicUsize>,
    }

    impl crate::engine::provider::Provider for CountingProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: self.name.clone(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            // One package, so a query that reaches this provider calls `list`:
            // a zero `list_calls` then means it was skipped, not that there
            // was nothing to list.
            Box::pin(async {
                Ok(Box::new(std::iter::once(Ok(ListPackageResponse {
                    pkg: PkgBuf::from("any"),
                }))) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    /// Provider that emits a `State` from every package it's probed for, and
    /// records every `GetRequest.states` it observes. Used to verify
    /// `probe_segments` walks parent packages and feeds the result into `get`.
    struct ProbeRecorder {
        name: String,
        get_states: SArc<std::sync::Mutex<Vec<Vec<State>>>>,
    }

    impl crate::engine::provider::Provider for ProbeRecorder {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: self.name.clone(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let states = req.states.clone();
            let recorder = SArc::clone(&self.get_states);
            Box::pin(async move {
                recorder.lock().expect("get_states lock").push(states);
                Err(GetError::NotFound)
            })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            let name = self.name.clone();
            let pkg = req.package.clone();
            Box::pin(async move {
                Ok(ProbeResponse {
                    states: vec![State {
                        package: pkg,
                        provider: name,
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    #[tokio::test]
    async fn probe_segments_walks_parent_packages() -> anyhow::Result<()> {
        let root = tempdir()?;
        let get_states = SArc::new(std::sync::Mutex::new(Vec::<Vec<State>>::new()));
        let get_states_clone = SArc::clone(&get_states);
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| {
            Box::new(ProbeRecorder {
                name: "rec".to_string(),
                get_states: SArc::clone(&get_states_clone),
            })
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let states = SArc::clone(&engine)
            .probe_segments(&rs, &PkgBuf::from("a/b/c"))
            .await?;

        let pkgs: Vec<String> = states
            .iter()
            .map(|s| s.package.as_str().to_string())
            .collect();
        assert_eq!(pkgs, vec!["a/b/c", "a/b", "a", ""]);
        for s in states.iter() {
            assert_eq!(s.provider, "rec");
        }

        // get_spec should also forward the accumulated states.
        let addr = Addr::new(PkgBuf::from("a/b/c"), "t".to_string(), Default::default());
        let _ = SArc::clone(&engine).get_spec(rs, &addr).await;
        let recorded = get_states.lock().unwrap();
        assert_eq!(recorded.len(), 1, "get called once");
        let recorded_pkgs: Vec<String> = recorded[0]
            .iter()
            .map(|s| s.package.as_str().to_string())
            .collect();
        assert_eq!(recorded_pkgs, vec!["a/b/c", "a/b", "a", ""]);
        Ok(())
    }

    /// A provider over a fixed package set whose `probe` is slow, with a
    /// per-package delay the test picks. Tracks peak in-flight probes.
    struct SlowProbe {
        pkgs: Vec<String>,
        delay: SArc<dyn Fn(usize) -> Duration + Send + Sync>,
        inflight: SArc<AtomicUsize>,
        peak: SArc<AtomicUsize>,
    }

    impl crate::engine::provider::Provider for SlowProbe {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "slowprobe".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            let items: Vec<anyhow::Result<ListPackageResponse>> = self
                .pkgs
                .iter()
                .map(|p| {
                    Ok(ListPackageResponse {
                        pkg: PkgBuf::from(p.as_str()),
                    })
                })
                .collect();
            Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            let pkg = req.package.clone();
            // Packages this provider does not own (the always-on built-in
            // `@heph/fs`) cost nothing and declare nothing.
            let Some(idx) = self.pkgs.iter().position(|p| p == pkg.as_str()) else {
                return Box::pin(async { Ok(ProbeResponse { states: vec![] }) });
            };
            let d = (self.delay)(idx);
            let (inflight, peak) = (SArc::clone(&self.inflight), SArc::clone(&self.peak));
            Box::pin(async move {
                let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(d).await;
                inflight.fetch_sub(1, Ordering::SeqCst);
                Ok(ProbeResponse {
                    states: vec![State {
                        package: pkg,
                        provider: "slowprobe".to_string(),
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    fn slow_probe_engine(
        pkgs: Vec<String>,
        delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
        inflight: SArc<AtomicUsize>,
        peak: SArc<AtomicUsize>,
    ) -> anyhow::Result<(SArc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let delay: SArc<dyn Fn(usize) -> Duration + Send + Sync> = SArc::new(delay);
        engine.register_provider(move |_| {
            Box::new(SlowProbe {
                pkgs: pkgs.clone(),
                delay: SArc::clone(&delay),
                inflight: SArc::clone(&inflight),
                peak: SArc::clone(&peak),
            })
        })?;
        Ok((SArc::new(engine), root))
    }

    fn states_under_of(engine: &SArc<Engine>, rs: &SArc<RequestState>) -> EngineProviderExecutor {
        EngineProviderExecutor::new(SArc::downgrade(engine), SArc::clone(rs))
    }

    /// An engine over `faults`' providers, registered in that order, each
    /// listing the packages `listed`, with `skip` as its `fs.skip`.
    fn faulty_engine(
        skip: &[&str],
        listed: &[&str],
        faults: Vec<crate::engine::fault_provider::Faults>,
    ) -> anyhow::Result<(SArc<Engine>, hcore::fsutil::TempDir)> {
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(Config {
            fs_skip: skip.iter().map(|s| (*s).to_string()).collect(),
            ..Config::for_tests(root.path())
        })?;
        for f in faults {
            let targets = listed
                .iter()
                .map(|p| hbuiltins::pluginstatictarget::Target {
                    addr: format!("//{p}:t"),
                    driver: "bash".to_string(),
                    ..Default::default()
                })
                .collect();
            let provider = crate::engine::fault_provider::FaultProvider::new(targets, f)?;
            engine.register_provider(move |_| Box::new(provider))?;
        }
        Ok((SArc::new(engine), root))
    }

    /// A provider named `name` declaring one state in each of `pkgs`, whose
    /// `k` is its position there: a package named twice declares two.
    fn declares(name: &'static str, pkgs: &[&str]) -> crate::engine::fault_provider::Faults {
        crate::engine::fault_provider::Faults {
            name: Some(name),
            states: (0u64..)
                .zip(pkgs)
                .map(|(i, p)| {
                    let k = hcore::htvalue::Value::Uint(i);
                    let state = std::collections::HashMap::from([("k".to_string(), k)]);
                    ((*p).to_string(), state)
                })
                .collect(),
            ..Default::default()
        }
    }

    async fn declared_at(
        engine: &SArc<Engine>,
        pkg: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Ok(states_under_of(engine, &engine.new_state())
            .states_at(&PkgBuf::from(pkg))
            .await?
            .into_iter()
            .map(|s| (s.provider, s.package.into_string()))
            .collect())
    }

    /// `states_at(pkg)` probes `pkg` alone: its parent and its child both fail
    /// to probe, and neither fails the call. The states come in
    /// provider-registration order, here not the alphabetical one.
    #[tokio::test]
    async fn states_at_probes_only_the_package_in_registration_order() -> anyhow::Result<()> {
        let mut zeta = declares("zeta", &["foo"]);
        zeta.fail_probe = vec![String::new(), "foo/deep".to_string()];
        let (engine, _root) = faulty_engine(
            &[],
            &["", "foo", "foo/deep", "bar"],
            vec![zeta, declares("alpha", &["foo", "bar"])],
        )?;

        let at_foo = |p: &str| (p.to_string(), "foo".to_string());
        assert_eq!(
            declared_at(&engine, "foo").await?,
            [at_foo("zeta"), at_foo("alpha")]
        );
        // The package's own failure is still one.
        let err = declared_at(&engine, "foo/deep").await.expect_err("broken");
        assert!(
            format!("{err:#}").contains("probing package `//foo/deep`"),
            "{err:#}"
        );
        Ok(())
    }

    /// `states_at(p)` is `states_under(p)` kept to `p`, value for value and in
    /// the same order: providers in registration order, each one's states in
    /// declaration order.
    #[tokio::test]
    async fn states_at_equals_states_under_kept_to_the_package() -> anyhow::Result<()> {
        let declared = ["foo", "foo/child", "foo"];
        let (engine, _root) = faulty_engine(
            &[],
            &["foo", "foo/child"],
            vec![declares("zeta", &declared), declares("alpha", &declared)],
        )?;
        let rs = engine.new_state();
        let exec = states_under_of(&engine, &rs);
        let foo = PkgBuf::from("foo");
        let seen = |states: Vec<State>| -> Vec<_> {
            states
                .into_iter()
                .map(|s| (s.provider, s.package, s.state))
                .collect()
        };

        let under = seen(exec.states_under(&foo).await?);
        assert_eq!(under.len(), 6, "the child's are under it: {under:?}");
        let kept: Vec<_> = under.into_iter().filter(|(_, p, _)| *p == foo).collect();
        let order: Vec<_> = kept
            .iter()
            .map(|(provider, _, state)| (provider.as_str(), state.get("k").cloned()))
            .collect();
        let k = |i| Some(hcore::htvalue::Value::Uint(i));
        assert_eq!(
            order,
            [
                ("zeta", k(0)),
                ("zeta", k(2)),
                ("alpha", k(0)),
                ("alpha", k(2))
            ]
        );

        // From a request of its own, so no probe is answered by the walk's.
        let rs = engine.new_state();
        let at = seen(states_under_of(&engine, &rs).states_at(&foo).await?);
        assert_eq!(at, kept);
        Ok(())
    }

    /// Two kinds of package declare nothing, though a provider probed for one
    /// would answer: one `fs.skip` excludes, by directory or by glob, and a
    /// path that is not a package's, which a provider would join onto the root
    /// and leave the workspace. Any other is probed, listed by a walk or not.
    #[tokio::test]
    async fn states_at_answers_nothing_for_a_skipped_or_malformed_package() -> anyhow::Result<()> {
        let refused = [
            "skipped",
            "skipped/below",
            "a/node_modules/b",
            "/foo",
            "../foo",
            "foo/",
            "foo/../foo",
        ];
        let mut pkgs = refused.to_vec();
        pkgs.extend(["foo", "", "unlisted"]);
        let (engine, _root) = faulty_engine(
            &["skipped", "**/node_modules/**"],
            &["", "foo"],
            vec![declares("faulty", &pkgs)],
        )?;
        for pkg in refused {
            assert_eq!(declared_at(&engine, pkg).await?, [], "{pkg:?}");
        }
        for pkg in ["foo", "", "unlisted"] {
            assert_eq!(declared_at(&engine, pkg).await?.len(), 1, "{pkg:?}");
        }
        Ok(())
    }

    /// Invariant 1: `states_under` never reads listed facts — lying facts give
    /// the same states as honest ones, under either trust.
    #[tokio::test]
    async fn states_under_ignores_listed_facts() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FactsFn, FaultProvider, Faults};
        use crate::engine::listed::ListedFactsTrust;
        use hmodel::htmatcher::ListedFacts;

        let mut seen = Vec::new();
        for (lie, trust) in [
            (false, ListedFactsTrust::Trust),
            (true, ListedFactsTrust::Trust),
            (true, ListedFactsTrust::Ignore),
        ] {
            let root = tempdir()?;
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root.path())
            })?;
            let provider = FaultProvider::new(
                vec![hbuiltins::pluginstatictarget::Target {
                    addr: "//foo/x:t".to_string(),
                    driver: "bash".to_string(),
                    ..Default::default()
                }],
                Faults {
                    states: vec![(
                        "foo/x".to_string(),
                        std::collections::HashMap::from([(
                            "k".to_string(),
                            hcore::htvalue::Value::Bool(true),
                        )]),
                    )],
                    listed_facts: lie.then(|| {
                        FactsFn::new(|_, _| Some(ListedFacts::default().with_labels(["lie"])))
                    }),
                    ..Default::default()
                },
            )?;
            engine.register_provider(move |_| Box::new(provider))?;
            let engine = SArc::new(engine);
            let rs = engine.new_state_with_listed_facts_trust(trust);
            let states = states_under_of(&engine, &rs)
                .states_under(&PkgBuf::from(""))
                .await?;
            seen.push(
                states
                    .iter()
                    .map(|s| format!("{} {} {:?}", s.package.as_str(), s.provider, s.state))
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(seen[0], seen[1]);
        assert_eq!(seen[0], seen[2]);
        assert!(!seen[0].is_empty(), "the probe declared a state");
        Ok(())
    }

    /// `states_under`'s output order is a build input, not a display detail:
    /// plugin-go feeds it straight into `variant::build_universe`, which walks it
    /// in order to build the module variant universe, which fixes the order its
    /// `list` emits library addrs in — and that reaches a def hash.
    ///
    /// So the fan-out must be `buffered`, never `buffer_unordered`. The delays
    /// here make the probes complete in the exact reverse of listing order, so a
    /// `buffer_unordered` implementation returns the reverse sequence.
    #[tokio::test]
    async fn states_under_returns_states_in_package_order_not_completion_order()
    -> anyhow::Result<()> {
        const N: usize = 8;
        let pkgs: Vec<String> = (0..N).map(|i| format!("p{i:02}")).collect();
        let (engine, _root) = slow_probe_engine(
            pkgs.clone(),
            // First package probed sleeps longest, last sleeps least.
            |i| Duration::from_millis(((N - i) * 15) as u64),
            SArc::new(AtomicUsize::new(0)),
            SArc::new(AtomicUsize::new(0)),
        )?;
        let rs = engine.new_state();

        let states = states_under_of(&engine, &rs)
            .states_under(&PkgBuf::from(""))
            .await?;

        let got: Vec<String> = states
            .iter()
            .filter(|s| s.provider == "slowprobe")
            .map(|s| s.package.as_str().to_string())
            .collect();
        assert_eq!(
            got, pkgs,
            "states must accumulate in package-listing order even though the \
             probes complete in the reverse order"
        );
        Ok(())
    }

    /// The same walk, overlapped: `for pkg { for provider { probe.await } }` paid
    /// the sum of every probe. plugin-go calls this for a whole module root
    /// before it can emit a single addr, so it sits on the critical path of a
    /// Go workspace's discovery.
    /// `states_under(prefix)` means "the packages at or under `prefix`" — and a
    /// probe is not cheap: `pluginbuildfile::probe` is `run_pkg`, a whole-package
    /// Starlark evaluation holding a `PKG_EVAL_SLOTS` permit.
    ///
    /// It used to probe the *whole workspace* for any prefix. `list_packages`'s
    /// prefix is only a hint — the buildfile provider ignores it, as the fake
    /// here does — and this walk, unlike `Engine::query`, never re-pruned what
    /// came back. plugin-go calls it once per first-party library package with
    /// the module root, so a `heph run <label> //some/dir/...` in a workspace
    /// with a root-level module paid a full-workspace evaluation per library.
    /// `Engine::packages` now applies the matcher itself, which is what bounds
    /// this to the subtree.
    #[tokio::test]
    async fn states_under_probes_only_packages_under_the_prefix() -> anyhow::Result<()> {
        /// Records every package it is asked to probe; ignores the list prefix.
        struct RecordingProbe {
            pkgs: Vec<String>,
            probed: SArc<std::sync::Mutex<Vec<String>>>,
        }

        impl crate::engine::provider::Provider for RecordingProbe {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "recording".to_string(),
                })
            }
            fn list<'a>(
                &'a self,
                _req: ListRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
            fn list_packages<'a>(
                &'a self,
                _req: ListPackagesRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<
                    Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>,
                >,
            > {
                let items: Vec<anyhow::Result<ListPackageResponse>> = self
                    .pkgs
                    .iter()
                    .map(|p| {
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from(p.as_str()),
                        })
                    })
                    .collect();
                Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
            }
            fn get<'a>(
                &'a self,
                _req: GetRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                let pkg = req.package.clone();
                self.probed
                    .lock()
                    .expect("probed")
                    .push(pkg.as_str().to_string());
                Box::pin(async move {
                    Ok(ProbeResponse {
                        states: vec![State {
                            package: pkg,
                            provider: "recording".to_string(),
                            state: Default::default(),
                        }],
                    })
                })
            }
        }

        let probed = SArc::new(std::sync::Mutex::new(Vec::new()));
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let pkgs: Vec<String> = ["bar", "foo", "foo/deep", "foobar", "unrelated"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        engine.register_provider(enclose!((probed) move |_| Box::new(RecordingProbe {
            pkgs: pkgs.clone(),
            probed: SArc::clone(&probed),
        })))?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let states = states_under_of(&engine, &rs)
            .states_under(&PkgBuf::from("foo"))
            .await?;

        let mut got = probed.lock().expect("probed").clone();
        got.sort();
        // `foobar` is not under `foo` — the scope is a package prefix, not a
        // string one.
        assert_eq!(got, vec!["foo".to_string(), "foo/deep".to_string()]);
        let declared: Vec<&str> = states.iter().map(|s| s.package.as_str()).collect();
        assert_eq!(declared, vec!["foo", "foo/deep"]);
        Ok(())
    }

    /// A failed `states_under` walk must stop probing.
    ///
    /// `Buffered` refills its queue from the underlying iterator on *every*
    /// poll, so `while probes.next().await.is_some() {}` walks the entire
    /// remaining `(package, provider)` sequence rather than the K in flight.
    /// Without the `stop` flag each of those pulls runs a real probe — and
    /// `pluginbuildfile::probe` is `run_pkg`, a whole-package Starlark
    /// evaluation holding a `PKG_EVAL_SLOTS` permit. The observable difference
    /// is stark: the whole workspace gets evaluated *after* the walk has
    /// already failed.
    ///
    /// The drain itself stays — it finishes this request's in-flight probes
    /// before the error escapes, rather than tearing them down from inside the
    /// `mem_states_under` cell they run under. (Since #241 dropping them would
    /// not *leak*: an abandoned cell now evicts itself and drops its future. The
    /// drain is about ordering, not liveness.) What the flag buys is that the
    /// drain costs a cheap poll per remaining pair instead of a package
    /// evaluation per remaining pair.
    #[tokio::test]
    async fn failed_states_under_walk_stops_probing() -> anyhow::Result<()> {
        /// Counts real probes; the first package it is asked about fails.
        struct CountingFailProbe {
            pkgs: Vec<String>,
            probes: SArc<AtomicUsize>,
        }

        impl crate::engine::provider::Provider for CountingFailProbe {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "countingfail".to_string(),
                })
            }
            fn list<'a>(
                &'a self,
                _req: ListRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
            fn list_packages<'a>(
                &'a self,
                _req: ListPackagesRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<
                    Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>,
                >,
            > {
                let items: Vec<anyhow::Result<ListPackageResponse>> = self
                    .pkgs
                    .iter()
                    .map(|p| {
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from(p.as_str()),
                        })
                    })
                    .collect();
                Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
            }
            fn get<'a>(
                &'a self,
                _req: GetRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                let pkg = req.package.clone();
                let Some(idx) = self.pkgs.iter().position(|p| p == pkg.as_str()) else {
                    return Box::pin(async { Ok(ProbeResponse { states: vec![] }) });
                };
                let probes = SArc::clone(&self.probes);
                Box::pin(async move {
                    probes.fetch_add(1, Ordering::SeqCst);
                    // Yield so the fan-out actually fills before the first
                    // result is consumed — otherwise a single-threaded runtime
                    // could complete pair 0 before any sibling starts and the
                    // test would prove nothing about the drain.
                    tokio::task::yield_now().await;
                    if idx == 0 {
                        anyhow::bail!("probe blew up on package 0");
                    }
                    Ok(ProbeResponse {
                        states: vec![State {
                            package: pkg,
                            provider: "countingfail".to_string(),
                            state: Default::default(),
                        }],
                    })
                })
            }
        }

        // Large enough that "bounded" and "the whole workspace" cannot be
        // confused on any core count.
        const N: usize = 400;
        let pkgs: Vec<String> = (0..N).map(|i| format!("p{i:04}")).collect();
        let probes = SArc::new(AtomicUsize::new(0));
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(enclose!((probes) move |_| Box::new(CountingFailProbe {
            pkgs: pkgs.clone(),
            probes: SArc::clone(&probes),
        })))?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let err = states_under_of(&engine, &rs)
            .states_under(&PkgBuf::from(""))
            .await
            .expect_err("package 0's probe fails, so the walk must fail");
        assert!(
            format!("{err:#}").contains("blew up"),
            "expected the probe's error, got: {err:#}"
        );

        // Package 0 is the first pair submitted, so `buffered` surfaces its
        // error before anything later. Everything already in flight when that
        // lands still counts — the bound is K-ish, not 1 — but the ~N-K pairs
        // behind it must cost nothing.
        let ran = probes.load(Ordering::SeqCst);
        let k = crate::engine::fanout::discovery_concurrency();
        assert!(
            ran <= k * 4,
            "a failed walk must stop probing: ran {ran} probes over {N} packages \
             (K={k}). Unbounded would be ~{N} — the whole workspace evaluated \
             after the walk had already failed."
        );
        Ok(())
    }

    #[tokio::test]
    async fn states_under_overlaps_probes() -> anyhow::Result<()> {
        const N: usize = 8;
        let delay = Duration::from_millis(40);
        let pkgs: Vec<String> = (0..N).map(|i| format!("p{i:02}")).collect();
        let inflight = SArc::new(AtomicUsize::new(0));
        let peak = SArc::new(AtomicUsize::new(0));
        let (engine, _root) = slow_probe_engine(
            pkgs,
            move |_| delay,
            SArc::clone(&inflight),
            SArc::clone(&peak),
        )?;
        let rs = engine.new_state();

        let start = std::time::Instant::now();
        let states = states_under_of(&engine, &rs)
            .states_under(&PkgBuf::from(""))
            .await?;
        let elapsed = start.elapsed();

        assert_eq!(
            states.iter().filter(|s| s.provider == "slowprobe").count(),
            N
        );
        // A serial `for pkg { for provider { probe.await } }` peaks at exactly
        // one in-flight probe, on every machine.
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "probes must overlap; serial discovery peaks at 1 in-flight probe"
        );
        // The buffer interleaves this provider's slow probes with the built-in
        // `fs` provider's instant ones, so only about K/2 slow probes are live
        // at once. At K=2 — a 1-CPU cgroup, where `available_parallelism`
        // reports 1 — that is ~1, and no wall-clock bound can distinguish
        // overlapped from serial. Rather than assert something vacuous there,
        // the timing claim is made only where it means something; `peak > 1`
        // above is the machine-independent half and carries the test either way.
        let k = crate::engine::fanout::discovery_concurrency();
        if k >= 4 {
            assert!(
                elapsed < delay * (N as u32) * 3 / 4,
                "overlapped probing of {N} packages at K={k} must beat serial ({:?}), \
                 took {elapsed:?}",
                delay * (N as u32)
            );
        }
        Ok(())
    }

    /// `heph inspect functions` prints `<plugin>.<signature>`, sorted by plugin
    /// then function. Moving functions from providers to plugins moved no
    /// line: every function-bearing plugin's name was its provider's.
    #[test]
    fn inspect_functions_output_unchanged() {
        let root = tempdir().unwrap();
        let _rt = crate::engine::test_rt_enter();
        // `fs` and `auth` are auto-registered by `Engine::new`.
        let engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })
        .unwrap();
        let lines: Vec<String> = engine
            .functions()
            .into_iter()
            .map(|(plugin, _, rendered)| format!("{plugin}.{rendered}"))
            .collect();
        let mut sorted = lines.clone();
        sorted.sort();
        assert_eq!(lines, sorted, "sorted by plugin, then function");
        let fs: Vec<&str> = lines
            .iter()
            .map(String::as_str)
            .filter(|l| l.starts_with("fs."))
            .collect();
        assert_eq!(
            fs,
            [
                "fs.base(path: string) -> string",
                "fs.dir(path: string) -> string",
                "fs.glob(pattern: string) -> list[string]",
                "fs.join(*elems: string) -> string",
                "fs.parent(filename: string) -> string | null",
            ]
        );
        assert!(
            lines.iter().any(|l| l.starts_with("auth.env(")),
            "the auth bundle's functions are listed: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|l| l.starts_with("fs.") || l.starts_with("auth.")),
            "{lines:?}"
        );
    }

    // Repro: `//...` (PackagePrefix("")) must surface targets in the ROOT
    // package's BUILD file, not just nested packages.
    #[tokio::test]
    async fn query_recursive_includes_root_build_file() -> anyhow::Result<()> {
        let root = tempdir()?;
        // Root-package BUILD.
        std::fs::write(
            root.path().join("BUILD"),
            r#"target(name = "root_t", driver = "d")"#,
        )?;
        // Nested-package BUILD.
        std::fs::create_dir_all(root.path().join("sub"))?;
        std::fs::write(
            root.path().join("sub").join("BUILD"),
            r#"target(name = "sub_t", driver = "d")"#,
        )?;

        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(|init| {
            Box::new(hplugin_buildfile::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let addrs: Vec<Addr> = SArc::clone(&engine)
            .query(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        let names: Vec<&str> = addrs.iter().map(|a| a.name.as_str()).collect();
        assert!(
            names.contains(&"sub_t"),
            "nested target must be found: {names:?}"
        );
        assert!(
            names.contains(&"root_t"),
            "root-package target must be found: {names:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn engine_wires_plugin_functions_into_buildfile() -> anyhow::Result<()> {
        // End-to-end: the engine's sealed registry carries the `fs` plugin's
        // `glob` function, and the buildfile provider reads it through the slot
        // in its `PluginInit`, so a BUILD calling `heph.fs.glob` resolves at
        // spec time.
        let root = tempdir()?;
        std::fs::write(root.path().join("a.txt"), "")?;
        std::fs::write(root.path().join("b.txt"), "")?;
        std::fs::write(root.path().join("c.md"), "")?;
        std::fs::write(
            root.path().join("BUILD"),
            r#"target(name = "t", driver = "d", srcs = heph.fs.glob("*.txt"))"#,
        )?;

        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        // `fs` is auto-registered by `Engine::new`.
        engine.register_provider(|init| {
            Box::new(hplugin_buildfile::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let addr = Addr::new(PkgBuf::from(""), "t".to_string(), Default::default());
        let spec = SArc::clone(&engine).get_spec(rs, &addr).await?;

        let mut srcs = match spec.spec.config.get("srcs") {
            Some(hcore::htvalue::Value::List(l)) => l
                .iter()
                .map(|e| match e {
                    hcore::htvalue::Value::String(s) => s.clone(),
                    other => panic!("expected string, got {other:?}"),
                })
                .collect::<Vec<_>>(),
            other => panic!("expected list, got {other:?}"),
        };
        srcs.sort();
        assert_eq!(srcs, vec!["a.txt".to_string(), "b.txt".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn skip_providers_excludes_provider_from_query() -> anyhow::Result<()> {
        let root = tempdir()?;
        let list_calls = SArc::new(AtomicUsize::new(0));
        let list_calls_clone = SArc::clone(&list_calls);
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| {
            Box::new(CountingProvider {
                name: "test_provider".to_string(),
                list_calls: SArc::clone(&list_calls_clone),
            })
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();
        let skipped_rs = rs.with_skip_provider("test_provider");

        let executor = EngineProviderExecutor::new(SArc::downgrade(&engine), skipped_rs);

        let _addrs = executor
            .query(&Matcher::Package(PkgBuf::from("any")), &[])
            .await?;

        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            0,
            "skipped provider must not be called during query"
        );
        Ok(())
    }

    /// The `get` executor builds its skipping state only on the first callback,
    /// and that state still skips its own provider and inherits every skip from
    /// the state it was derived from — here, an outer `get`'s.
    #[tokio::test]
    async fn for_get_executor_skips_lazily_and_inherits_skips() -> anyhow::Result<()> {
        let root = tempdir()?;
        let a_calls = SArc::new(AtomicUsize::new(0));
        let b_calls = SArc::new(AtomicUsize::new(0));
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        for (name, calls) in [("provider_a", &a_calls), ("provider_b", &b_calls)] {
            let calls = SArc::clone(calls);
            engine.register_provider(move |_| {
                Box::new(CountingProvider {
                    name: name.to_string(),
                    list_calls: SArc::clone(&calls),
                })
            })?;
        }
        let engine = SArc::new(engine);
        let provider = |name: &str| {
            engine
                .providers
                .iter()
                .find(|p| p.name == name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("provider {name} not registered"))
        };
        let rs = engine.new_state();

        let outer =
            EngineProviderExecutor::for_get(SArc::downgrade(&engine), rs, provider("provider_a")?);
        assert!(
            outer.skipping_rs.get().is_none(),
            "no callback yet, so no skipping state either"
        );
        let inner = EngineProviderExecutor::for_get(
            SArc::downgrade(&engine),
            SArc::clone(outer.rs()),
            provider("provider_b")?,
        );

        inner
            .query(&Matcher::Package(PkgBuf::from("any")), &[])
            .await?;

        assert_eq!(
            (
                a_calls.load(Ordering::SeqCst),
                b_calls.load(Ordering::SeqCst)
            ),
            (0, 0),
            "the nested query must skip both the outer and the inner provider"
        );

        // Control: without a skip, the same query lists through both, so the
        // zeros above are the skip's doing.
        EngineProviderExecutor::new(SArc::downgrade(&engine), engine.new_state())
            .query(&Matcher::Package(PkgBuf::from("any")), &[])
            .await?;
        assert_eq!(
            (
                a_calls.load(Ordering::SeqCst),
                b_calls.load(Ordering::SeqCst)
            ),
            (1, 1),
            "an unskipped query lists through every provider"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_engine_result_not_found() -> anyhow::Result<()> {
        let root = tempdir()?;
        let cfg = Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        };

        let engine = Arc::new(Engine::new(cfg)?);
        let rs = engine.new_state();
        let addr = Addr::new(
            PkgBuf::from("non"),
            "existent".to_string(),
            Default::default(),
        );

        let result = engine
            .clone()
            .result_addr(rs, &addr, OutputMatcher::None, &ResultOptions::default())
            .await;
        assert!(result.is_err());
        let err = result.err().unwrap();

        // The full error chain must mention the address and the not-found cause.
        let full_chain = format!("{:#}", err);
        assert!(
            full_chain.contains("non:existent"),
            "expected addr in error chain: {full_chain}"
        );
        assert!(
            full_chain.contains("target not found"),
            "expected 'target not found' in error chain: {full_chain}"
        );

        Ok(())
    }

    use hbuiltins::pluginstatictarget;
    use std::collections::HashMap;

    fn static_target(addr: &str, labels: &[&str], deps: &[&str]) -> pluginstatictarget::Target {
        let mut deps_map = HashMap::new();
        if !deps.is_empty() {
            deps_map.insert("".to_string(), deps.iter().map(|s| s.to_string()).collect());
        }
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some("true".to_string()),
            out: HashMap::new(),
            codegen: None,
            deps: deps_map,
            labels: labels.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// I1, I9: a consumer's def hash covers the `${runtime_read://…}` text and
    /// the `runtime_read/1` marker, never the producer's value. The marker is
    /// there iff the config carries a claimed runtime read — a `${read:}` or a
    /// bash `${runtime_read}` keeps the key it always had.
    #[tokio::test]
    async fn runtime_read_text_and_marker_in_def_hash_not_the_value() -> anyhow::Result<()> {
        use crate::engine::deferred::RUNTIME_READ_DEF_HASH_MARKER as MARKER;
        // The consumer's def hash with `//pkg:c` running `consumer` and the
        // producer `//pkg:p` running `producer`.
        async fn hash(consumer: &str, producer: &str) -> anyhow::Result<Vec<u8>> {
            let engine = engine_with(vec![
                run_target("//pkg:p", &[], producer),
                run_target("//pkg:c", &[], consumer),
            ])?;
            let addr = hmodel::htaddr::parse_addr("//pkg:c")?;
            let def = engine.clone().get_def(engine.new_state(), &addr).await?;
            Ok(def.target_def.hash.clone())
        }

        let rr = "echo ${runtime_read://pkg:p}";
        let v1 = hash(rr, "echo v1 > out").await?;
        assert!(
            v1.ends_with(MARKER),
            "a claimed runtime read carries the marker"
        );
        // The producer changing — its command, and so its value — moves nothing.
        assert_eq!(v1, hash(rr, "echo v2 > out").await?);
        // The reference text does.
        assert_ne!(
            v1,
            hash("echo ${runtime_read://pkg:p} ", "echo v1 > out").await?
        );
        assert_ne!(
            v1,
            hash("echo ${runtime_read://pkg:p|g}", "echo v1 > out").await?
        );

        // No claimed runtime read, no marker.
        for other in [
            "echo ${read://pkg:p}",
            "echo ${runtime_read}",
            "echo $${runtime_read://pkg:p}",
            "echo hi",
        ] {
            let h = hash(other, "echo v1 > out").await?;
            assert!(!h.ends_with(MARKER), "{other}");
        }
        Ok(())
    }

    /// Exec target with a custom `run` command (e.g. `"exit 1"` to fail, or a
    /// script that emits log lines). Used by the error-handling tests.
    fn run_target(addr: &str, deps: &[&str], run: &str) -> pluginstatictarget::Target {
        let mut deps_map = HashMap::new();
        if !deps.is_empty() {
            deps_map.insert("".to_string(), deps.iter().map(|s| s.to_string()).collect());
        }
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some(run.to_string()),
            out: HashMap::new(),
            codegen: None,
            deps: deps_map,
            labels: vec![],
            ..Default::default()
        }
    }

    /// Target with a named codegen-tree output. Used to exercise matchers
    /// (like `TreeOutputTo`) that only resolve at def level — those force the
    /// executor's query to call `get_def(candidate)`, which is the path the
    /// dep_dag cycle detector guards.
    fn codegen_target(
        addr: &str,
        labels: &[&str],
        out_group: &str,
        deps: &[&str],
    ) -> pluginstatictarget::Target {
        let mut deps_map = HashMap::new();
        if !deps.is_empty() {
            deps_map.insert("".to_string(), deps.iter().map(|s| s.to_string()).collect());
        }
        let mut out = HashMap::new();
        out.insert(out_group.to_string(), vec![format!("{out_group}/")]);
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some("true".to_string()),
            out,
            codegen: Some("copy".to_string()),
            deps: deps_map,
            labels: labels.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn engine_with(targets: Vec<pluginstatictarget::Target>) -> anyhow::Result<Arc<Engine>> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok(Arc::new(engine))
    }

    /// Like [`engine_with_home`] but wired to a read+write remote cache at
    /// `remote_uri` (a `file://` dir). Used to assert the per-target
    /// `remote_enabled` gate on remote upload/download. The returned `TempDir`
    /// backs the engine's home/lock dirs and must be held alive for the test.
    fn engine_with_remote(
        targets: Vec<pluginstatictarget::Target>,
        remote_uri: &str,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            remote_caches: vec![crate::engine::RemoteCacheDef {
                name: "shared".to_string(),
                uri: remote_uri.to_string(),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            }],
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok((Arc::new(engine), root))
    }

    /// Exec target that keeps local caching on but disables the remote cache
    /// (`cache = {enabled: true, remote: false}`) — the shape the nix driver
    /// emits because its output embeds host-local `/nix/store` paths.
    fn no_remote_target(addr: &str) -> pluginstatictarget::Target {
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some("true".to_string()),
            cache: Some(hcore::htvalue::Value::Map(HashMap::from([
                ("enabled".to_string(), hcore::htvalue::Value::Bool(true)),
                ("remote".to_string(), hcore::htvalue::Value::Bool(false)),
            ]))),
            ..Default::default()
        }
    }

    /// Count regular files under `dir`, recursively. An empty count means the
    /// remote cache received nothing.
    fn count_files(dir: &std::path::Path) -> usize {
        let mut n = 0;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                n += count_files(&path);
            } else {
                n += 1;
            }
        }
        n
    }

    /// Drain background uploads tracked by the request's `bg_pending` counter so
    /// the remote-cache assertions observe a settled state.
    async fn drain_bg(rs: Arc<crate::engine::request_state::RequestState>) {
        let bg = rs.bg_pending();
        // Takes the request by value and releases it before waiting. Some
        // background work is only *submitted* when the request state drops (the
        // post-write cache trim) and holds a slot until then, so a waiter that
        // keeps `rs` alive waits on a counter that cannot reach zero. `heph run`
        // unwinds in this order too — the drain loop runs after the app future,
        // which owns the request, has returned.
        drop(rs);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bg.load(Ordering::Acquire) > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "bg_pending never drained"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A target that disables its remote cache (`remote_enabled = false`) must
    /// never be uploaded to the remote — otherwise another machine pulls an
    /// artifact whose host-local paths it lacks (the nix-wrapper `exit 127`
    /// bug). The control target (remote on) proves the path is otherwise live.
    #[tokio::test]
    async fn remote_upload_honors_per_target_remote_enabled() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());

        // Remote-disabled target: must leave the remote empty.
        let (engine, _home) = engine_with_remote(vec![no_remote_target("//pkg:off")], &remote_uri)?;
        let addr_off = hmodel::htaddr::parse_addr("//pkg:off")?;
        let rs = engine.new_state();
        engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr_off,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(rs).await;
        assert_eq!(
            count_files(remote.path()),
            0,
            "remote_enabled=false target must not be uploaded to the remote cache"
        );

        // Control: a default (remote-on) target with the same shape DOES upload,
        // proving the assertion above is the gate doing its job, not a dead path.
        let remote_on = tempdir()?;
        let remote_on_uri = format!("file://{}", remote_on.path().display());
        let (engine, _home) =
            engine_with_remote(vec![static_target("//pkg:on", &[], &[])], &remote_on_uri)?;
        let addr_on = hmodel::htaddr::parse_addr("//pkg:on")?;
        let rs = engine.new_state();
        engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr_on,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(rs).await;
        assert!(
            count_files(remote_on.path()) > 0,
            "remote-enabled target must upload to the remote cache"
        );
        Ok(())
    }

    /// The symmetric download gate: even when the remote *has* a matching
    /// revision, a `remote_enabled = false` target must execute locally rather
    /// than pull it — pulling would land an artifact whose host-local paths this
    /// machine lacks. Exec's def hash excludes the cache config, so the on/off
    /// targets share a `hashin` and the seeded entry is a genuine candidate.
    #[tokio::test]
    async fn remote_download_honors_per_target_remote_enabled() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        // Seed the remote: a default target executes and uploads.
        let (seeder, _seeder_home) =
            engine_with_remote(vec![static_target("//pkg:t", &[], &[])], &remote_uri)?;
        let rs = seeder.new_state();
        seeder
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(rs).await;
        assert!(
            count_files(remote.path()) > 0,
            "seed must populate the remote"
        );

        // Cold engine, same addr but remote disabled: must execute, never pull.
        let (off, _off_home) = engine_with_remote(vec![no_remote_target("//pkg:t")], &remote_uri)?;
        let (res, events) = resolve_collecting_events(&off, &addr).await;
        res.expect("remote-off target must resolve");
        assert!(
            events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "remote-off target must execute locally, not pull: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::RemoteCacheReadStart { addr } if addr == "//pkg:t"
            )),
            "remote-off target must not attempt a remote pull: {events:?}"
        );

        // Control: cold engine, default target, same addr — pulls the seeded
        // entry instead of executing, proving the entry was a live candidate.
        let (on, _on_home) =
            engine_with_remote(vec![static_target("//pkg:t", &[], &[])], &remote_uri)?;
        let (res, events) = resolve_collecting_events(&on, &addr).await;
        res.expect("remote-on target must resolve");
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::RemoteCacheReadStart { addr } if addr == "//pkg:t"
            )),
            "remote-on target must attempt a remote pull: {events:?}"
        );
        assert!(
            !events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "remote-on target must use the remote hit, not execute: {events:?}"
        );
        Ok(())
    }

    /// Bash target that actually writes an output, so a cache hit has a blob to
    /// materialize — a no-output target has nothing to pull and would never reach
    /// the lazy path.
    fn out_target(addr: &str) -> pluginstatictarget::Target {
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "bash".to_string(),
            run: Some("echo hi > $OUT".to_string()),
            out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
            codegen: None,
            deps: HashMap::new(),
            labels: vec![],
            ..Default::default()
        }
    }

    /// [`engine_with_remote`] wired to the bash driver, for targets that need a
    /// shell to produce an output.
    fn engine_with_remote_bash(
        targets: Vec<pluginstatictarget::Target>,
        remote_uri: &str,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            remote_caches: vec![crate::engine::RemoteCacheDef {
                name: "shared".to_string(),
                uri: remote_uri.to_string(),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            }],
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok((Arc::new(engine), root))
    }

    /// Object store that still advertises every object but can only serve
    /// manifests — a revision whose blobs were reclaimed after their manifest was
    /// written, or a backend erroring on blob reads only.
    struct EvictedBlobBackend {
        /// Directory of a `file://` remote seeded by a real engine, so the
        /// manifest it serves is the genuine one for the target's `hashin`.
        root: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for EvictedBlobBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            if !key.ends_with(crate::engine::remote_cache::REMOTE_MANIFEST) {
                // The blob is gone, even though `exists` still claims otherwise.
                return Ok(None);
            }
            match std::fs::read(self.root.join(key)) {
                Ok(bytes) => Ok(Some(Box::pin(std::io::Cursor::new(bytes)))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        async fn open_write(
            &self,
            _key: &str,
        ) -> anyhow::Result<Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            anyhow::bail!("read-only stub backend")
        }
        /// Still advertised: this is what makes the pull, not the probe, discover
        /// that the bytes are gone.
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        /// Also still advertised — the presence check lists the revision, and the
        /// seeded `file://` tree really does hold every object. Only `open_read`
        /// lies, which is the point: the loss is discovered mid-read.
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            let dir = self.root.join(prefix);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return Ok(Vec::new());
            };
            Ok(entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect())
        }
    }

    /// A revision the remote advertised but cannot actually serve must rebuild the
    /// target, not fail the run.
    ///
    /// The hit is decided from the manifest plus a presence check, so the bytes can
    /// still disappear before the read: an object expired in that window, or the
    /// blob GET failed. That leaves the engine holding a confirmed "already built"
    /// entry with nothing behind it — which must degrade to executing the target,
    /// exactly as a plain cache miss would have.
    ///
    /// The caller reads one group of two: one reading all of them would find the
    /// loss before the hit is announced (see
    /// `an_expired_blob_found_by_the_download_is_a_plain_miss`).
    #[tokio::test]
    async fn unservable_remote_blob_rebuilds_instead_of_failing() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let target = || pluginstatictarget::Target {
            run: Some("echo a > $OUT_A; echo b > $OUT_B".to_string()),
            out: HashMap::from([
                ("a".to_string(), vec!["a.txt".to_string()]),
                ("b".to_string(), vec!["b.txt".to_string()]),
            ]),
            ..out_target("//pkg:t")
        };

        // Seed the remote for real, so the stub serves a genuine manifest.
        let (seeder, _seeder_home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let seed_rs = seeder.new_state();
        seeder
            .clone()
            .result_addr(
                seed_rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(seed_rs).await;

        // Cold engine whose remote serves the manifest, claims the blobs exist,
        // and then cannot produce them.
        let (engine, _home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let mut engine = engine;
        let home = engine.home.to_path_buf();
        Arc::get_mut(&mut engine)
            .expect("engine must not be shared yet")
            .remote_caches = crate::engine::RemoteCacheSet::backend_slot(
            Arc::new(EvictedBlobBackend {
                root: remote.path().to_path_buf(),
            }),
            home,
        );

        let (res, events) = resolve_collecting_events_with(
            &engine,
            &addr,
            OutputMatcher::Exact(vec!["a".to_string()]),
            &ResultOptions::default(),
        )
        .await;
        res.expect("an unservable remote revision must rebuild, not fail the run");
        assert!(
            events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "the target must be rebuilt when its advertised blobs cannot be served: {events:?}"
        );
        // The hit was announced once, and taken back once, before the rebuild ran:
        // a consumer folding the stream moves the one remote hit to a miss.
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::CacheOutcome { addr, outcome: hcore::events::CacheOutcomeKind::RemoteHit, .. }
                    if addr == "//pkg:t"
            )),
            1,
            "expected exactly one RemoteHit outcome: {events:?}"
        );
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::CacheOutcome { .. }
            )),
            1,
            "a rebuilt hit is still one outcome: {events:?}"
        );
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::CacheHitRebuilt { addr, was: hcore::events::CacheHitKind::Remote }
                    if addr == "//pkg:t"
            )),
            1,
            "expected exactly one CacheHitRebuilt{{was: Remote}}: {events:?}"
        );
        let pos = |pred: fn(&BuildEventKind) -> bool| events.iter().position(|e| pred(&e.kind));
        let rebuilt = pos(|e| matches!(e, BuildEventKind::CacheHitRebuilt { .. }))
            .expect("rebuilt event present");
        let execute = pos(|e| matches!(e, BuildEventKind::ExecuteStart { .. }))
            .expect("execute event present");
        assert!(
            rebuilt < execute,
            "the hit must be taken back before the rebuild starts: {events:?}"
        );
        Ok(())
    }

    /// A local `manifest-v1.borsh` whose blobs are not resident, over a remote
    /// that holds a v2 revision of the same hashin, must rebuild, not fail.
    ///
    /// The upgrade path: an older heph mirrored the remote manifest lazily (v1,
    /// bare blob names, no blobs), and the remote now holds this version's v2
    /// revision under suffixed names. The remote cannot serve a bare name, so
    /// the hit degrades to a rebuild like any other unobtainable blob.
    #[tokio::test]
    async fn local_v1_manifest_over_a_v2_remote_rebuilds() -> anyhow::Result<()> {
        use crate::engine::local_cache::{MANIFEST_V1, ManifestV2};

        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        let (seeder, _seeder_home) =
            engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let seed_rs = seeder.new_state();
        seeder
            .clone()
            .result_addr(
                seed_rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(seed_rs).await;
        let hashins = seeder.local_cache.list_target_entries(&addr)?;
        let [hashin] = hashins.as_slice() else {
            panic!("expected one seeded revision, got {hashins:?}");
        };
        let seeded = Engine::read_manifest_from(&seeder.local_cache, &addr, hashin)?
            .expect("the seeder wrote a manifest");

        // What an older heph's lazy mirror left behind: a v1 manifest with the
        // same hashouts, bare names, raw encoding, and no blobs.
        let v1 = ManifestV2 {
            version: "1.0.0".to_string(),
            target: seeded.target.clone(),
            created_at_nanos: seeded.created_at_nanos,
            hashin: seeded.hashin.clone(),
            artifacts: seeded
                .artifacts
                .iter()
                .map(|a| {
                    let v2_name = crate::engine::cache_codec::remote_entry_name(&a.name);
                    let bare = crate::engine::cache_codec::V2_SUFFIXES
                        .iter()
                        .find_map(|s| v2_name.strip_suffix(s))
                        .expect("every v2 name is suffixed");
                    crate::engine::local_cache::ManifestArtifact {
                        name: bare.to_string(),
                        encoding: crate::engine::local_cache::ManifestArtifactEncoding::None,
                        ..a.clone()
                    }
                })
                .collect(),
        };
        let (engine, _home) = engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let mut w = engine.local_cache.writer(&addr, hashin, MANIFEST_V1)?;
        borsh::to_writer(&mut w, &v1)?;
        w.commit()?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("a v1 manifest the v2 remote cannot serve must rebuild, not fail");
        assert!(
            events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "the target must be rebuilt: {events:?}"
        );
        Ok(())
    }

    /// Serves a seeded `file://` tree faithfully while counting every request,
    /// split the way the object stores bill them: metadata (GET of a small
    /// object, HEAD, LIST) versus blob transfers.
    ///
    /// Writes are accepted and discarded — a rebuild mid-test re-uploads, and the
    /// fixture must not mutate underneath the assertions.
    #[derive(Default)]
    struct CountingRemoteBackend {
        root: std::path::PathBuf,
        /// GETs of the manifest object, HEADs, and revision LISTs — the requests
        /// a presence check costs.
        metadata: AtomicUsize,
        /// The revision LISTs among `metadata`.
        lists: AtomicUsize,
        /// GETs of a blob object: real bytes moving.
        blobs: AtomicUsize,
        /// Milliseconds each blob GET waits before answering, so concurrent
        /// readers overlap.
        blob_delay_ms: std::sync::atomic::AtomicU64,
    }

    impl CountingRemoteBackend {
        fn new(root: &std::path::Path) -> Self {
            Self {
                root: root.to_path_buf(),
                ..Default::default()
            }
        }
        fn metadata(&self) -> usize {
            self.metadata.load(Ordering::SeqCst)
        }
        fn blobs(&self) -> usize {
            self.blobs.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for CountingRemoteBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            if key.ends_with(crate::engine::remote_cache::REMOTE_MANIFEST) {
                self.metadata.fetch_add(1, Ordering::SeqCst);
            } else {
                self.blobs.fetch_add(1, Ordering::SeqCst);
                let delay = self.blob_delay_ms.load(Ordering::SeqCst);
                if delay > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
            }
            match std::fs::read(self.root.join(key)) {
                Ok(bytes) => Ok(Some(Box::pin(std::io::Cursor::new(bytes)))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        async fn open_write(
            &self,
            _key: &str,
        ) -> anyhow::Result<Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            Ok(Box::pin(tokio::io::sink()))
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            self.metadata.fetch_add(1, Ordering::SeqCst);
            Ok(self.root.join(key).exists())
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            self.metadata.fetch_add(1, Ordering::SeqCst);
            self.lists.fetch_add(1, Ordering::SeqCst);
            let Ok(entries) = std::fs::read_dir(self.root.join(prefix)) else {
                return Ok(Vec::new());
            };
            Ok(entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect())
        }
    }

    /// Bash target with an output and (optionally) deps, so a graph can be built
    /// whose interior node is only ever resolved for its `hashout`.
    fn out_target_with_deps(addr: &str, deps: &[&str]) -> pluginstatictarget::Target {
        let mut deps_map = HashMap::new();
        if !deps.is_empty() {
            deps_map.insert("".to_string(), deps.iter().map(|s| s.to_string()).collect());
        }
        pluginstatictarget::Target {
            deps: deps_map,
            ..out_target(addr)
        }
    }

    /// Swap `engine`'s remote set for one backed by `backend`.
    fn with_counting_remote(
        engine: Arc<Engine>,
        backend: Arc<CountingRemoteBackend>,
    ) -> Arc<Engine> {
        let mut engine = engine;
        let home = engine.home.to_path_buf();
        Arc::get_mut(&mut engine)
            .expect("engine must not be shared yet")
            .remote_caches = crate::engine::RemoteCacheSet::backend_slot(backend, home);
        engine
    }

    async fn resolve(
        engine: &Arc<Engine>,
        rs: &Arc<crate::engine::request_state::RequestState>,
        addr: &Addr,
        outputs: OutputMatcher,
    ) -> anyhow::Result<Arc<EResult>> {
        engine
            .clone()
            .result_addr(rs.clone(), addr, outputs, &ResultOptions::default())
            .await
    }

    fn hashouts(res: &EResult) -> Vec<String> {
        let mut h: Vec<String> = res
            .artifacts_meta
            .iter()
            .map(|m| m.hashout.clone())
            .collect();
        h.sort();
        h
    }

    /// A remote-served graph must cost nothing on the second run.
    ///
    /// Run 1 mirrors each revision's manifest into the local cache and pulls only
    /// the blobs the top-level target reads; the interior node is resolved for its
    /// `hashout` alone, so none of its bytes ever land. A mirrored manifest names
    /// blobs that are not resident, which used to make every later run re-prove
    /// they were still obtainable — one manifest GET plus one revision LIST per
    /// interior node, per run, under the per-addr lock. Nothing reads those bytes,
    /// so nothing may pay for them.
    #[tokio::test]
    async fn a_second_run_over_a_remote_served_graph_issues_no_metadata_requests()
    -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let app = hmodel::htaddr::parse_addr("//pkg:app")?;
        let targets = || {
            vec![
                out_target("//pkg:lib"),
                out_target_with_deps("//pkg:app", &["//pkg:lib"]),
            ]
        };

        // Seed the remote for real: both revisions, uploaded by a live engine.
        let (seeder, _seeder_home) = engine_with_remote_bash(targets(), &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &app, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
        let (engine, _home) = engine_with_remote_bash(targets(), &remote_uri)?;
        let engine = with_counting_remote(engine, backend.clone());

        // Run 1: cold local cache, so both manifests are fetched and mirrored.
        let rs1 = engine.new_state();
        resolve(&engine, &rs1, &app, OutputMatcher::All).await?;
        // A run ends by dropping its state — which releases the riding read locks
        // its results hold. Run 2 must start from the same footing a fresh process
        // would. `drain_bg` takes the state by value and drops it before waiting,
        // so handing it over *is* that drop.
        drain_bg(rs1).await;
        let after_run1 = backend.metadata();
        assert!(
            after_run1 > 0,
            "run 1 must actually go to the remote, or the test proves nothing"
        );
        assert!(
            backend.blobs() > 0,
            "run 1 must pull the requested target's bytes"
        );

        // Run 2: every manifest is local and every blob anyone reads is local.
        let rs2 = engine.new_state();
        resolve(&engine, &rs2, &app, OutputMatcher::All).await?;
        drain_bg(rs2).await;
        assert_eq!(
            backend.metadata(),
            after_run1,
            "a fully-cached second run must issue no metadata request at all"
        );
        Ok(())
    }

    /// A remote hit is proven by one LIST, except for a caller about to read
    /// every output of a small revision: its downloads are the proof. Either
    /// way it is one announced hit that runs nothing.
    #[tokio::test]
    async fn a_remote_hit_lists_only_what_the_caller_does_not_download() -> anyhow::Result<()> {
        let two_outputs = |run: &str| pluginstatictarget::Target {
            run: Some(run.to_string()),
            out: HashMap::from([
                ("a".to_string(), vec!["a.txt".to_string()]),
                ("b".to_string(), vec!["b.txt".to_string()]),
            ]),
            ..out_target("//pkg:t")
        };
        let small = "echo a > $OUT_A; echo b > $OUT_B";
        // Compresses to nothing: the limit is on the decoded size.
        let large = "head -c 5000000 /dev/zero > $OUT_A; echo b > $OUT_B";
        let exact = |groups: &[&str]| {
            OutputMatcher::Exact(groups.iter().map(|g| (*g).to_string()).collect())
        };
        for (case, run, outputs, lists, blobs) in [
            ("all of it", small, OutputMatcher::All, 0, 2),
            ("every group by name", small, exact(&["b", "a"]), 0, 2),
            ("one group of two", small, exact(&["a"]), 1, 1),
            ("only the hashouts", small, OutputMatcher::None, 1, 0),
            ("all of a large one", large, OutputMatcher::All, 1, 2),
        ] {
            let remote = tempdir()?;
            let remote_uri = format!("file://{}", remote.path().display());
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let (seeder, _seeder_home) =
                engine_with_remote_bash(vec![two_outputs(run)], &remote_uri)?;
            let seed_rs = seeder.new_state();
            resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
            drain_bg(seed_rs).await;

            let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
            let (engine, _home) = engine_with_remote_bash(vec![two_outputs(run)], &remote_uri)?;
            let engine = with_counting_remote(engine, backend.clone());
            let (res, events) =
                resolve_collecting_events_with(&engine, &addr, outputs, &ResultOptions::default())
                    .await;
            res?;

            assert_eq!(backend.lists.load(Ordering::SeqCst), lists, "{case}: LISTs");
            assert_eq!(backend.blobs(), blobs, "{case}: blob GETs");
            assert_eq!(backend.metadata(), 1 + lists, "{case}: one manifest GET");
            assert_eq!(
                count_outcome(
                    &events,
                    "//pkg:t",
                    hcore::events::CacheOutcomeKind::RemoteHit
                ),
                1,
                "{case}: {events:?}"
            );
            assert_eq!(
                count_kind(&events, |e| matches!(
                    e,
                    BuildEventKind::ExecuteStart { .. }
                )),
                0,
                "{case}: {events:?}"
            );
        }
        Ok(())
    }

    /// A blob the remote expired, found out by the download that stands in for
    /// the listing, is an ordinary miss: the target runs, and no hit is
    /// announced and taken back.
    #[tokio::test]
    async fn an_expired_blob_found_by_the_download_is_a_plain_miss() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let (seeder, _seeder_home) =
            engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;
        // A recorded hashout the rebuild does not reproduce: had the manifest
        // been published as a hit first, the run would fail on it.
        retag_remote_hashouts(remote.path(), "deadbeefdeadbeef");
        assert!(evict_remote_blobs(remote.path()) > 0);

        let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
        let (engine, _home) = engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let engine = with_counting_remote(engine, backend.clone());
        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        assert_eq!(res?.artifacts.len(), 1, "the outputs must be served");

        assert_eq!(backend.lists.load(Ordering::SeqCst), 0, "no LIST");
        assert_eq!(
            count_outcome(&events, "//pkg:t", hcore::events::CacheOutcomeKind::Miss),
            1,
            "{events:?}"
        );
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::ExecuteStart { .. }
            )),
            1,
            "{events:?}"
        );
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::RemoteCacheHit { .. } | BuildEventKind::CacheHitRebuilt { .. }
            )),
            0,
            "{events:?}"
        );
        Ok(())
    }

    /// An open right after a remote hit, while the mirrored manifest is still
    /// a queued sqlite write: the listing misses it, so `open_log` lets the
    /// queue commit and looks again instead of answering "no log".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_log_after_a_remote_hit_waits_for_the_queued_manifest() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let target = || pluginstatictarget::Target {
            run: Some("echo a log line; echo hi > $OUT".to_string()),
            ..out_target("//pkg:t")
        };

        let (seeder, _seeder_home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let (engine, _home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        // The writer stays shut through the hit, so the mirrored manifest is
        // queued, not listed, when the open starts.
        let hold = engine.hold_local_cache_writes();
        let rs = engine.new_state();
        resolve(&engine, &rs, &addr, OutputMatcher::None).await?;
        drop(rs);

        let opener = tokio::spawn({
            let engine = Arc::clone(&engine);
            let addr = addr.clone();
            async move {
                let opts = crate::engine::log_api::LogOptions {
                    fetch_remote: true,
                    ..Default::default()
                };
                engine.open_log(&addr, &opts).await
            }
        });
        // Long enough for the open's first look to have missed.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(hold);
        let log = tokio::time::timeout(std::time::Duration::from_secs(30), opener)
            .await
            .context("open_log never returned")???
            .expect("the hit's log, once the queued manifest committed");
        assert_eq!(
            log.info().source,
            crate::engine::log_api::LogSource::Cache { remote: true }
        );
        let mut text = String::new();
        std::io::Read::read_to_string(&mut log.reader()?, &mut text)?;
        assert_eq!(text, "a log line\n");
        Ok(())
    }

    /// The last-line column's open (no `fetch_remote`) never waits on the
    /// sqlite write queue: with the writer shut and a remote hit's manifest
    /// still queued, its miss answers at once instead of waiting for every
    /// queued write to commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_log_without_fetch_does_not_wait_on_queued_writes() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let target = || pluginstatictarget::Target {
            run: Some("echo a log line; echo hi > $OUT".to_string()),
            ..out_target("//pkg:t")
        };

        let (seeder, _seeder_home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let (engine, _home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let hold = engine.hold_local_cache_writes();
        let rs = engine.new_state();
        resolve(&engine, &rs, &addr, OutputMatcher::None).await?;
        drop(rs);

        let opts = crate::engine::log_api::LogOptions::default();
        let open = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.open_log(&addr, &opts),
        )
        .await
        .context("a no-fetch open waited on the queued writes")??;
        assert!(open.is_none(), "the queued manifest is not listed yet");
        drop(hold);
        Ok(())
    }

    /// Two readers open a remote hit's log at once (a `heph log` and the
    /// TUI's pane): the blob is pulled once, and both read it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_opens_of_a_remote_log_fetch_its_blob_once() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let target = || pluginstatictarget::Target {
            run: Some("echo a log line; echo hi > $OUT".to_string()),
            ..out_target("//pkg:t")
        };

        let (seeder, _seeder_home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
        let (engine, _home) = engine_with_remote_bash(vec![target()], &remote_uri)?;
        let engine = with_counting_remote(engine, backend.clone());
        // A remote hit for the hashout only: the manifest is mirrored, the
        // log's blob stays remote.
        let rs = engine.new_state();
        resolve(&engine, &rs, &addr, OutputMatcher::None).await?;
        drain_bg(rs).await;
        // The mirrored manifest is a queued write until the writer commits
        // it, and `list_target_entries`, which `open_log` finds entries by,
        // does not wait on the queue (see
        // `a_queued_revision_is_invisible_to_list_target_entries_and_awaited_by_exists`).
        // A slow commit (linux/amd64 CI) left the entry unlisted.
        engine.sqlite_writes.drain_queued_writes().await;

        let before = backend.blobs();
        backend.blob_delay_ms.store(200, Ordering::SeqCst);
        let opts = crate::engine::log_api::LogOptions {
            fetch_remote: true,
            ..Default::default()
        };
        let (a, b) = tokio::join!(engine.open_log(&addr, &opts), engine.open_log(&addr, &opts));
        for log in [a?, b?] {
            let log = log.expect("a stored log");
            assert_eq!(
                log.info().source,
                crate::engine::log_api::LogSource::Cache { remote: true }
            );
            let mut text = String::new();
            std::io::Read::read_to_string(&mut log.reader()?, &mut text)?;
            assert_eq!(text, "a log line\n");
        }
        assert_eq!(
            backend.blobs() - before,
            1,
            "the second open waits for the first fetch instead of pulling again"
        );
        Ok(())
    }

    /// The trace the lazy remote lookup has to survive: a manifest mirrored with
    /// none of its blobs, the remote's copies gone, a dependent that folds the
    /// `hashout` and only *then* needs the bytes.
    ///
    /// The hashout-only leg must not touch the network — that is the whole point,
    /// and it means a build that only needs hashouts rides out a remote outage.
    /// The leg that wants bytes must then look the revision up for itself, find it
    /// unservable, rebuild — and reproduce exactly the `hashout`s the first leg
    /// already folded into its cache key.
    #[tokio::test]
    async fn a_folded_hashout_survives_the_bytes_going_away() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        let (seeder, _seeder_home) =
            engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
        let (engine, _home) = engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let engine = with_counting_remote(engine, backend.clone());

        // Run 1 — hashout only. The manifest is mirrored; no blob is pulled.
        let rs1 = engine.new_state();
        let folded = resolve(&engine, &rs1, &addr, OutputMatcher::None).await?;
        // End of run 1: `drain_bg` takes the state by value and drops it before
        // waiting, which is what releases its riding read locks — so run 2 starts
        // from the same footing a fresh process would.
        drain_bg(rs1).await;
        let promised = hashouts(&folded);
        assert!(
            !promised.is_empty(),
            "a hashout-only resolve must still report the revision's metas"
        );
        assert!(
            folded.artifacts.is_empty(),
            "a hashout-only resolve must carry no artifact"
        );
        assert_eq!(backend.blobs(), 0, "no byte may move for a hashout");
        // The result carries the riding read guards too, so it has to go as well.
        drop(folded);

        // The remote loses the bytes but keeps the manifest — an object-store
        // lifecycle rule expiring blobs is exactly this.
        let removed = evict_remote_blobs(remote.path());
        assert!(removed > 0, "the test must actually evict a blob");

        // Run 2, leg 1 — the dependent folds the hashout again. The manifest is
        // local now, so this must be answered without a single request, expired
        // blobs or not.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs2 = engine.new_state_with_events(true, Some(tx));
        let before = backend.metadata();
        let again = resolve(&engine, &rs2, &addr, OutputMatcher::None).await?;
        assert_eq!(hashouts(&again), promised);
        assert_eq!(
            backend.metadata(),
            before,
            "a hashout-only hit on a mirrored manifest must not consult the remote"
        );

        // Run 2, leg 2 — now someone wants the bytes. Same addr, same shared
        // resolution cell, which so far has never looked for a remote. It must
        // look now, find the revision unservable, and rebuild.
        let full = resolve(&engine, &rs2, &addr, OutputMatcher::All).await?;
        assert_eq!(full.artifacts.len(), 1, "the outputs must be served");
        assert!(
            backend.metadata() > before,
            "the leg that needs bytes must be the one that looks the revision up"
        );
        assert_eq!(
            hashouts(&full),
            promised,
            "the rebuild must reproduce the hashouts the first leg already folded"
        );
        drop(rs2);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "the target must be rebuilt once its bytes turn out to be unobtainable: {events:?}"
        );
        Ok(())
    }

    /// Same trace, but the revision's recorded `hashout` no longer matches what
    /// the target produces — a non-reproducible target, forced here by rewriting
    /// the remote manifest before it is mirrored.
    ///
    /// The dependent has already folded the recorded `hashout` into its own key by
    /// the time the rebuild happens, so silently accepting the new one publishes a
    /// cache entry describing outputs that never existed. It has to fail, and the
    /// message has to name the target and both hashouts.
    #[tokio::test]
    async fn a_rebuild_that_changes_the_hashout_fails_loudly() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        let (seeder, _seeder_home) =
            engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let seed_rs = seeder.new_state();
        resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
        drain_bg(seed_rs).await;

        let real = retag_remote_hashouts(remote.path(), "deadbeefdeadbeef");
        assert!(!real.is_empty(), "the seeded manifest must be rewritten");

        let backend = Arc::new(CountingRemoteBackend::new(remote.path()));
        let (engine, _home) = engine_with_remote_bash(vec![out_target("//pkg:t")], &remote_uri)?;
        let engine = with_counting_remote(engine, backend.clone());

        // A dependent folds the (now wrong) hashout, mirroring the manifest.
        let rs1 = engine.new_state();
        let folded = resolve(&engine, &rs1, &addr, OutputMatcher::None).await?;
        // Takes the state by value and drops it before waiting — that drop is
        // what releases the run's riding read locks.
        drain_bg(rs1).await;
        assert_eq!(hashouts(&folded), vec!["deadbeefdeadbeef".to_string()]);
        // The result carries the riding read guards too, so it has to go as well.
        drop(folded);

        assert!(evict_remote_blobs(remote.path()) > 0);

        // Asking for the bytes rebuilds — and the rebuild disagrees.
        let rs2 = engine.new_state();
        let Err(err) = resolve(&engine, &rs2, &addr, OutputMatcher::All).await else {
            panic!("a rebuild that changes the hashout must not be accepted");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("//pkg:t"), "must name the target: {msg}");
        assert!(
            msg.contains("deadbeefdeadbeef"),
            "must name the hashout dependents already folded: {msg}"
        );
        for h in &real {
            assert!(msg.contains(h), "must name the rebuilt hashout: {msg}");
        }
        // The target-failure context already names the addr; the reconcile's
        // own first line — all a one-line renderer shows after it — must lead
        // with what to do.
        let own = err.root_cause().to_string();
        assert!(
            own.lines()
                .next()
                .is_some_and(|l| l.starts_with("re-run to continue")),
            "the first line must lead with what to do: {msg}"
        );
        drop(err);
        drain_bg(rs2).await;

        // What the message promises: the rebuild replaced the cached revision, so
        // the next run is served the rebuilt outputs, from the cache, and succeeds.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs3 = engine.new_state_with_events(true, Some(tx));
        let healed = resolve(&engine, &rs3, &addr, OutputMatcher::All).await?;
        assert_eq!(healed.artifacts.len(), 1, "the outputs must be served");
        let mut want = real.clone();
        want.sort();
        let mut got = hashouts(&healed);
        got.sort();
        assert_eq!(got, want, "the next run must see the rebuilt hashouts");
        drop(healed);
        drop(rs3);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            !events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "the rebuilt revision must be a cache hit on the next run: {events:?}"
        );
        Ok(())
    }

    /// Delete every blob object under a seeded remote, keeping the manifests —
    /// what an object-store lifecycle rule does. Returns how many were removed.
    fn evict_remote_blobs(dir: &std::path::Path) -> usize {
        let mut removed = 0;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                removed += evict_remote_blobs(&path);
            } else if path.file_name().and_then(|n| n.to_str())
                != Some(crate::engine::remote_cache::REMOTE_MANIFEST)
            {
                std::fs::remove_file(&path).expect("evict blob");
                removed += 1;
            }
        }
        removed
    }

    /// Rewrite every `hashout` in every remote manifest under `dir` to `tag`,
    /// returning the ones replaced. Fakes a revision whose recorded outputs do not
    /// match what the target actually builds.
    fn retag_remote_hashouts(dir: &std::path::Path, tag: &str) -> Vec<String> {
        let mut replaced = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return replaced;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                replaced.extend(retag_remote_hashouts(&path, tag));
                continue;
            }
            if path.file_name().and_then(|n| n.to_str())
                != Some(crate::engine::remote_cache::REMOTE_MANIFEST)
            {
                continue;
            }
            let bytes = std::fs::read(&path).expect("read remote manifest");
            let mut manifest: crate::engine::remote_cache::RemoteManifest =
                borsh::from_slice(&bytes).expect("parse remote manifest");
            for a in &mut manifest.artifacts {
                replaced.push(std::mem::replace(&mut a.hashout, tag.to_string()));
            }
            std::fs::write(&path, borsh::to_vec(&manifest).expect("serialize")).expect("rewrite");
        }
        replaced
    }

    /// A remote pull that lands a revision must emit `RemoteCacheHit` (not just
    /// the `RemoteCacheRead` span) so the cached count downstream — TUI header,
    /// GHA summary, telemetry — includes remote hits, not only local ones. A
    /// remote lookup that comes back empty must emit `RemoteCacheMiss`.
    #[tokio::test]
    async fn remote_hit_and_miss_emit_cache_events() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        // Cold engine, empty remote: the pull misses, so a `RemoteCacheMiss`
        // fires and the target executes.
        let (miss_engine, _miss_home) =
            engine_with_remote(vec![static_target("//pkg:t", &[], &[])], &remote_uri)?;
        let (res, events) = resolve_collecting_events(&miss_engine, &addr).await;
        res.expect("target must resolve on a remote miss");
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::RemoteCacheMiss { addr } if addr == "//pkg:t")
            ),
            1,
            "empty remote must emit exactly one RemoteCacheMiss: {events:?}"
        );
        // The remote lookup only runs after the local miss settles under the
        // write lock, and that miss is emitted once — not once per probe.
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::LocalCacheMiss { addr } if addr == "//pkg:t")
            ),
            1,
            "expected exactly one LocalCacheMiss: {events:?}"
        );
        assert!(
            !events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::RemoteCacheHit { addr, .. } if addr == "//pkg:t")
            ),
            "a miss must not emit RemoteCacheHit: {events:?}"
        );

        // Seed the remote deterministically: a fresh engine sharing the remote
        // executes and uploads, guaranteeing the revision is present to pull.
        let (seeder, _seeder_home) =
            engine_with_remote(vec![static_target("//pkg:t", &[], &[])], &remote_uri)?;
        let seed_rs = seeder.new_state();
        seeder
            .clone()
            .result_addr(
                seed_rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drain_bg(seed_rs).await;
        assert!(
            count_files(remote.path()) > 0,
            "seed must populate the remote"
        );

        // Cold engine against the seeded remote: the pull hits, emitting
        // `RemoteCacheHit` and skipping execution.
        let (hit_engine, _hit_home) =
            engine_with_remote(vec![static_target("//pkg:t", &[], &[])], &remote_uri)?;
        let (res, events) = resolve_collecting_events(&hit_engine, &addr).await;
        res.expect("target must resolve on a remote hit");
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::RemoteCacheHit { addr, .. } if addr == "//pkg:t")
            ),
            1,
            "a remote pull must emit exactly one RemoteCacheHit: {events:?}"
        );
        // A remote-served target is a local miss exactly once — the shape the
        // TUI/telemetry summaries render on a remote-backed cold run.
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::LocalCacheMiss { addr } if addr == "//pkg:t")
            ),
            1,
            "expected exactly one LocalCacheMiss: {events:?}"
        );
        assert!(
            !events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:t")
            ),
            "a remote hit must not execute: {events:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_spec_cross_target_cycle_returns_typed_error() -> anyhow::Result<()> {
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &[]),
            static_target("//pkg:b", &[], &[]),
        ])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let addr_b = hmodel::htaddr::parse_addr("//pkg:b")?;
        let rs = engine.new_state();

        // a→b: succeeds, records edge.
        engine
            .clone()
            .get_spec(rs.with_parent(addr_a.clone()), &addr_b)
            .await?;

        // b→a: would close the cycle. Cycle check fires before memoizer.
        let err = engine
            .clone()
            .get_spec(rs.with_parent(addr_b.clone()), &addr_a)
            .await
            .err()
            .expect("expected cycle error");
        assert!(
            err.downcast_ref::<CycleError>().is_some(),
            "expected CycleError, got: {err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_def_cross_target_cycle_returns_typed_error() -> anyhow::Result<()> {
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &[]),
            static_target("//pkg:b", &[], &[]),
        ])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let addr_b = hmodel::htaddr::parse_addr("//pkg:b")?;
        let rs = engine.new_state();

        engine
            .clone()
            .get_def(rs.with_parent(addr_a.clone()), &addr_b)
            .await?;

        let err = engine
            .clone()
            .get_def(rs.with_parent(addr_b.clone()), &addr_a)
            .await
            .err()
            .expect("expected cycle error");
        assert!(
            err.downcast_ref::<CycleError>().is_some(),
            "expected CycleError, got: {err:#}"
        );
        Ok(())
    }

    /// Provider whose `get` fails for one addr (and `NotFound` otherwise).
    ///
    /// With `fail_kind = Cycle` it raises a typed `CycleError` — modeling a
    /// provider that over-claims a name and induces a cycle deep in resolution
    /// (like the go provider over-claiming a buildfile codegen target), used to
    /// verify the engine *contains* the cycle by falling through to the next
    /// provider. With `fail_kind = Typed` it raises a plain typed error, the
    /// ordinary "this provider blew up" path that must surface with the addr
    /// attached.
    struct CyclingProvider {
        name: String,
        cycles_for: String,
        fail_kind: FailKind,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FailKind {
        Cycle,
        Typed,
    }

    /// A typed error carried out of a provider's `get`, so a test can assert the
    /// chain still downcasts after the engine attaches addr context.
    #[derive(Debug)]
    struct ProviderBlewUp;
    impl std::fmt::Display for ProviderBlewUp {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "provider blew up")
        }
    }
    impl std::error::Error for ProviderBlewUp {}
    impl crate::engine::provider::Provider for CyclingProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: self.name.clone(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let fails = req.addr.format() == self.cycles_for;
            let kind = self.fail_kind;
            let addr = req.addr.clone();
            Box::pin(async move {
                match (fails, kind) {
                    (false, _) => Err(GetError::NotFound),
                    (true, FailKind::Cycle) => {
                        Err(GetError::Other(CycleError::through(addr).into()))
                    }
                    (true, FailKind::Typed) => Err(GetError::Other(ProviderBlewUp.into())),
                }
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    fn engine_with_cycling(
        cycles_for: &str,
        statics: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<Arc<Engine>> {
        engine_with_failing(cycles_for, FailKind::Cycle, statics)
    }

    fn engine_with_failing(
        cycles_for: &str,
        fail_kind: FailKind,
        statics: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<Arc<Engine>> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        // Cycling provider FIRST, so `get_spec` hits it before the static one.
        let cycles_for = cycles_for.to_string();
        engine.register_provider(move |_| {
            Box::new(CyclingProvider {
                name: "cyc".to_string(),
                cycles_for: cycles_for.clone(),
                fail_kind,
            })
        })?;
        if !statics.is_empty() {
            let provider = pluginstatictarget::Provider::new(statics)?;
            engine.register_provider(move |_| Box::new(provider))?;
        }
        Ok(Arc::new(engine))
    }

    // A provider whose `get` cycles must not abort `get_spec`: the engine falls
    // through to the next provider that resolves the addr acyclically. This is
    // the engine-level containment that makes `q <label> .` find a buildfile
    // target even when the go provider (registered first) over-claims it.
    #[tokio::test]
    async fn get_spec_falls_through_a_cyclic_provider_to_the_next() -> anyhow::Result<()> {
        let engine = engine_with_cycling("//pkg:t", vec![static_target("//pkg:t", &["lbl"], &[])])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let spec = engine.clone().get_spec(engine.new_state(), &addr).await?;
        assert_eq!(
            spec.spec.labels,
            vec!["lbl".to_string()],
            "must resolve via the non-cyclic provider"
        );
        Ok(())
    }

    // When the ONLY provider serving an addr cycles, `get_spec` hard-fails with
    // the typed `CycleError` (loud) — never deadlocks, never silently NotFound.
    #[tokio::test]
    async fn get_spec_hard_fails_when_every_provider_cycles() -> anyhow::Result<()> {
        let engine = engine_with_cycling("//pkg:t", vec![])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let err = engine
            .clone()
            .get_spec(engine.new_state(), &addr)
            .await
            .err()
            .expect("expected a cycle error");
        assert!(
            hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).is_some(),
            "expected CycleError, got: {err:#}"
        );
        Ok(())
    }

    // A provider `get` failure must name the target it was resolving — without
    // it, non-tui output shows only the provider's own message with no clue
    // which addr triggered it. The context must wrap, not replace: the typed
    // error still has to downcast out of the chain.
    #[tokio::test]
    async fn get_spec_error_names_the_target_and_keeps_the_chain() -> anyhow::Result<()> {
        let engine = engine_with_failing("//pkg:t", FailKind::Typed, vec![])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        let err = engine
            .clone()
            .get_spec(engine.new_state(), &addr)
            .await
            .err()
            .expect("provider failure must propagate");

        let msg = format!("{err:#}");
        assert!(
            msg.contains("resolving target `//pkg:t`"),
            "must name the addr: {msg}"
        );
        assert!(
            msg.contains("provider blew up"),
            "must keep the provider's message: {msg}"
        );
        assert!(
            hcore::hmemoizer::downcast_chain_ref::<ProviderBlewUp>(&err).is_some(),
            "typed downcast must survive the context wrap: {msg}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_request_bails_before_executing() -> anyhow::Result<()> {
        // A request whose token is already cancelled must not resolve or
        // execute the target — it returns CancelledError immediately so a
        // ctrl-c'd build stops starting new work.
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let rs = engine.new_state();
        rs.ctoken().cancel();

        let err = engine
            .clone()
            .result_addr(rs, &addr_a, OutputMatcher::All, &ResultOptions::default())
            .await
            .err()
            .expect("cancelled request must error");
        assert!(
            err.downcast_ref::<CancelledError>().is_some(),
            "expected CancelledError, got: {err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_input_annotated_with_origin_hash() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target(
            "//pkg:a",
            &[],
            &["//@heph/query:q@expr=label(foo)"],
        )])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let rs = engine.new_state();

        let def = engine.clone().get_def(rs, &addr_a).await?;
        let input = def
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("expected query input");
        let origin = input
            .r#ref
            .r#ref
            .args
            .get("_origin")
            .expect("query input must be annotated with _origin");
        assert_eq!(*origin, addr_a.frozen_hash_str());
        Ok(())
    }

    #[tokio::test]
    async fn query_input_annotated_with_exclude_provider() -> anyhow::Result<()> {
        // Auto-injection: the dest's producing provider must be stamped onto
        // query inputs so they can't re-iterate that provider's targets.
        let engine = engine_with(vec![static_target(
            "//pkg:a",
            &[],
            &["//@heph/query:q@expr=label(foo)"],
        )])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let def = engine.clone().get_def(engine.new_state(), &addr_a).await?;
        let input = def
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("expected query input");
        let stamped = input
            .r#ref
            .r#ref
            .args
            .get("exclude_provider")
            .expect("query input must be annotated with exclude_provider");
        // engine_with registers pluginstatictarget under that name.
        assert_eq!(stamped, "pluginstatictarget");
        Ok(())
    }

    #[tokio::test]
    async fn query_input_user_exclude_provider_not_clobbered() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target(
            "//pkg:a",
            &[],
            &["//@heph/query:q@expr=label(foo),exclude_provider=__user__"],
        )])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let def = engine.clone().get_def(engine.new_state(), &addr_a).await?;
        let input = def
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("expected query input");
        let stamped = input.r#ref.r#ref.args.get("exclude_provider").unwrap();
        assert_eq!(
            stamped, "__user__",
            "user-supplied exclude_provider must not be overwritten"
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_spec_returns_engine_target_spec_with_provider_name() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let spec = engine.clone().get_spec(engine.new_state(), &addr_a).await?;
        assert_eq!(
            spec.provider, "pluginstatictarget",
            "EngineTargetSpec must carry the producing provider's name"
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_with_cyclic_candidate_skips_and_completes() -> anyhow::Result<()> {
        // //pkg:a is a codegen target whose output tree matches the query's
        // tree_output_to. The matcher resolves only at def level, so the
        // executor's query must call get_def(a). a's def transitively re-asks
        // for the same (per-dest annotated) query → cycle → a must be skipped
        // from its own query result. b is a sibling codegen target with no
        // query dep, so it has no cycle and is included.
        //
        // `exclude_provider=__none__` opts out of the auto-injected
        // exclusion of the dest's own provider — we want intra-provider
        // candidate enumeration here.
        // Matcher pkg is `pkg/gen` because the codegen output of a target at
        // `//pkg:*` with DirPath `gen/` lands in package `pkg/gen`.
        let q = "//@heph/query:q@expr=tree_output(pkg/gen),exclude_provider=__none__";
        let engine = engine_with(vec![
            codegen_target("//pkg:a", &[], "gen", &[q]),
            codegen_target("//pkg:b", &[], "gen", &[]),
        ])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let rs = engine.new_state();

        // Must not hang. Pre-fix this either deadlocked or surfaced
        // MemoizerCycleError (when HEPH_DEBUG_MEMOIZER_CYCLE=1).
        let def_a = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            engine.clone().get_def(rs.clone(), &addr_a),
        )
        .await
        .expect("get_def hung — cycle detection failed")?;

        // Pull the annotated query input out of a's def, then call get_spec on it
        // and assert a is excluded from the query result.
        let q_addr = def_a
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("annotated query input")
            .r#ref
            .r#ref
            .clone();
        let q_spec = engine.clone().get_spec(engine.new_state(), &q_addr).await?;
        let deps = match q_spec.config.get("deps") {
            Some(hcore::htvalue::Value::List(l)) => l,
            other => panic!("expected deps list, got {other:?}"),
        };
        let dep_strs: Vec<String> = deps
            .iter()
            .map(|v| match v {
                hcore::htvalue::Value::String(s) => s.clone(),
                other => panic!("expected string dep, got {other:?}"),
            })
            .collect();
        assert!(
            !dep_strs.iter().any(|s| s.starts_with("//pkg:a")),
            "cyclic candidate //pkg:a must be excluded from query result, got {dep_strs:?}"
        );
        assert!(
            dep_strs.iter().any(|s| s.starts_with("//pkg:b")),
            "non-cyclic candidate //pkg:b must be present, got {dep_strs:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_with_two_dests_returns_per_target_results() -> anyhow::Result<()> {
        // Two codegen targets both depending on the tree_output_to query. Per-
        // dest _origin annotation gives each its own mem_spec cell — a's query
        // excludes a but includes b, b's excludes b but includes a. Pre-fix
        // (shared cell) the first to compute would cache a result missing
        // itself, and the second target would see wrong data.
        //
        // `exclude_provider=__none__` opts out of the auto-injected exclusion
        // — we want both same-provider candidates to be enumerable.
        let q = "//@heph/query:q@expr=tree_output(pkg/gen),exclude_provider=__none__";
        let engine = engine_with(vec![
            codegen_target("//pkg:a", &[], "gen", &[q]),
            codegen_target("//pkg:b", &[], "gen", &[q]),
        ])?;
        let addr_a = hmodel::htaddr::parse_addr("//pkg:a")?;
        let addr_b = hmodel::htaddr::parse_addr("//pkg:b")?;
        let rs = engine.new_state();

        let def_a = engine.clone().get_def(rs.clone(), &addr_a).await?;
        let def_b = engine.clone().get_def(rs.clone(), &addr_b).await?;

        let q_addr_a = def_a
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("a's query input")
            .r#ref
            .r#ref
            .clone();
        let q_addr_b = def_b
            .target_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref.package.as_str() == hplugin_query::pluginquery::PACKAGE)
            .expect("b's query input")
            .r#ref
            .r#ref
            .clone();
        assert_ne!(
            q_addr_a, q_addr_b,
            "per-dest annotation must produce distinct query addrs"
        );

        let extract_deps = |spec: &TargetSpec| -> Vec<String> {
            match spec.config.get("deps") {
                Some(hcore::htvalue::Value::List(l)) => l
                    .iter()
                    .map(|v| match v {
                        hcore::htvalue::Value::String(s) => s.clone(),
                        other => panic!("expected string, got {other:?}"),
                    })
                    .collect(),
                other => panic!("expected deps list, got {other:?}"),
            }
        };

        let spec_a = engine
            .clone()
            .get_spec(engine.new_state(), &q_addr_a)
            .await?;
        let spec_b = engine
            .clone()
            .get_spec(engine.new_state(), &q_addr_b)
            .await?;
        let deps_a = extract_deps(&spec_a);
        let deps_b = extract_deps(&spec_b);

        assert!(
            !deps_a.iter().any(|s| s.starts_with("//pkg:a")),
            "a's query must exclude a, got {deps_a:?}"
        );
        assert!(
            deps_a.iter().any(|s| s.starts_with("//pkg:b")),
            "a's query must include b, got {deps_a:?}"
        );
        assert!(
            !deps_b.iter().any(|s| s.starts_with("//pkg:b")),
            "b's query must exclude b, got {deps_b:?}"
        );
        assert!(
            deps_b.iter().any(|s| s.starts_with("//pkg:a")),
            "b's query must include a, got {deps_b:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn result_fail_fast_on_bails_on_first_failure() -> anyhow::Result<()> {
        // Three targets in `pkg` each depending on a missing target. With
        // fail_fast=true (default), Engine::result must surface Err — no
        // BatchResult is returned.
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &["//missing:x"]),
            static_target("//pkg:b", &[], &["//missing:y"]),
            static_target("//pkg:c", &[], &["//missing:z"]),
        ])?;
        let rs = engine.new_state();
        let res = engine
            .clone()
            .result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        assert!(res.is_err(), "fail_fast=true must surface Err");
        Ok(())
    }

    /// Counts `get` calls — cumulative and concurrent — and parks each one
    /// until released.
    struct AdmissionGate {
        inner: pluginstatictarget::Provider,
        entered: SArc<AtomicUsize>,
        inflight: SArc<AtomicUsize>,
        peak: SArc<AtomicUsize>,
        gate: SArc<tokio::sync::Semaphore>,
    }

    impl crate::engine::provider::Provider for AdmissionGate {
        fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            self.inner.config(req)
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            self.inner.list(req, ctoken)
        }
        fn list_packages<'a>(
            &'a self,
            req: ListPackagesRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            self.inner.list_packages(req, ctoken)
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async move {
                self.entered.fetch_add(1, Ordering::SeqCst);
                let n = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(n, Ordering::SeqCst);
                // Park here until the test lets go, so every admitted task
                // is simultaneously in flight and the count is the plateau.
                let permit = self.gate.acquire().await;
                self.inflight.fetch_sub(1, Ordering::SeqCst);
                drop(permit);
                self.inner.get(req, ctoken).await
            })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            self.inner.probe(req, ctoken)
        }
    }

    /// `Engine::result` used to spawn one task per matched addr as fast as the
    /// matcher yielded them. The execute semaphore is taken *inside* `execute` —
    /// downstream of spec, def, link, hashin and probe, and only on a miss — so
    /// nothing bounded the resolve pipeline itself, and a selection of a hundred
    /// thousand meant a hundred thousand live state machines, queued blocking
    /// jobs, wakers and flock fds before a single target was known to need
    /// building.
    ///
    /// Gates the provider's `get` so every spawned task parks in the same place,
    /// then asserts the in-flight count plateaus at the limit rather than at the
    /// selection size.
    #[tokio::test]
    async fn top_level_resolution_is_admission_controlled() -> anyhow::Result<()> {
        // parallelism 1 keeps the limit small enough to overshoot cheaply.
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: Some(1),
            ..Config::for_tests(root.path())
        })?;
        let limit = Engine::top_level_spawn_limit(engine.fan_out);
        let targets: Vec<_> = (0..limit + 50)
            .map(|i| static_target(&format!("//pkg:t{i}"), &[], &[]))
            .collect();
        let selected = targets.len();

        let (entered, inflight, peak) = (
            SArc::new(AtomicUsize::new(0)),
            SArc::new(AtomicUsize::new(0)),
            SArc::new(AtomicUsize::new(0)),
        );
        let gate = SArc::new(tokio::sync::Semaphore::new(0));
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider = AdmissionGate {
            inner: pluginstatictarget::Provider::new(targets)?,
            entered: SArc::clone(&entered),
            inflight: SArc::clone(&inflight),
            peak: SArc::clone(&peak),
            gate: SArc::clone(&gate),
        };
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = SArc::new(engine);

        let rs = engine.new_state();
        let batch = tokio::spawn(enclose!((engine, rs) async move {
            engine
                .result(
                    rs,
                    &Matcher::Package(PkgBuf::from("pkg")),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
        }));

        // Wait for the plateau: every permit taken, every holder parked in `get`.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while inflight.load(Ordering::SeqCst) < limit {
            assert!(
                tokio::time::Instant::now() < deadline,
                "resolution never reached the limit; in flight {}",
                inflight.load(Ordering::SeqCst),
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Give an unbounded spawn loop room to overshoot if it is going to.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let observed = peak.load(Ordering::SeqCst);
        assert_eq!(
            observed, limit,
            "top-level resolution must plateau at the limit, not at the {selected} matched",
        );

        // Admission must be coupled to *completion*, not to elapsed time: an
        // implementation that merely spawned slowly would have passed the
        // plateau check above. Releasing exactly one holder must admit exactly
        // one more.
        gate.add_permits(1);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while entered.load(Ordering::SeqCst) < limit + 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "releasing one holder must admit one more; entered {}",
                entered.load(Ordering::SeqCst),
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // Cancelling while the enqueue loop is parked on a permit must return,
        // not wait out the slowest in-flight target.
        rs.ctoken().cancel();
        let res = tokio::time::timeout(std::time::Duration::from_secs(30), batch)
            .await
            .expect("a cancelled batch must not hang on the admission permit")
            .expect("join");
        // Release the parked holders so the engine's teardown isn't left with
        // tasks blocked inside the provider.
        gate.add_permits(selected);
        drop(res);
        Ok(())
    }

    /// The bound must not drop the tail. A selection larger than the limit has to
    /// resolve *every* matched addr — a `break` on the wrong branch or a leaked
    /// permit would wedge the loop after exactly `limit` and every other batch
    /// test in this file uses two or three targets, so none of them would notice.
    #[tokio::test]
    async fn a_selection_larger_than_the_limit_resolves_every_target() -> anyhow::Result<()> {
        let (engine, _root) = engine_with_parallelism(1, |fan_out| {
            (0..Engine::top_level_spawn_limit(fan_out) + 50)
                .map(|i| static_target(&format!("//pkg:t{i}"), &[], &[]))
                .collect()
        })?;
        let expected = Engine::top_level_spawn_limit(engine.fan_out) + 50;

        let rs = engine.new_state();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            engine.clone().result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .expect("the bounded enqueue loop must not wedge")?;

        assert_eq!(
            res.ok.len(),
            expected,
            "every matched target must resolve, not just the first window"
        );
        Ok(())
    }

    /// The deadlock-freedom argument, exercised rather than asserted in a
    /// comment.
    ///
    /// A permit is only ever taken by a *top-level* spawn: dep fan-out resolves
    /// inline inside the parent's task, and a memoizer cell is driven by
    /// whichever awaiter polls it, so a dep never needs a task of its own to be
    /// scheduled. The shape that would break it if that stopped holding is this
    /// one — the first `limit` matched addrs all depend on an addr the matcher
    /// yields *last*, so every permit is held by something waiting on a target
    /// that could never be admitted.
    #[tokio::test]
    async fn matched_targets_depending_on_a_late_matched_target_do_not_deadlock()
    -> anyhow::Result<()> {
        let (engine, _root) = engine_with_parallelism(1, |fan_out| {
            // `zzz` sorts last, so the walk yields it after every dependent.
            let mut targets = vec![static_target("//pkg:zzz", &[], &[])];
            targets.extend(
                (0..Engine::top_level_spawn_limit(fan_out) + 50)
                    .map(|i| static_target(&format!("//pkg:t{i}"), &[], &["//pkg:zzz"])),
            );
            targets
        })?;
        let expected = Engine::top_level_spawn_limit(engine.fan_out) + 51;

        let rs = engine.new_state();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            engine.clone().result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .expect("a selection whose admitted targets all await a late match must not deadlock")?;

        assert_eq!(res.ok.len(), expected);
        Ok(())
    }

    /// The limit is a sizing decision, so it gets a test rather than living only
    /// in a doc comment — otherwise the multiplier can be changed to anything and
    /// every test stays green.
    #[test]
    fn the_spawn_limit_is_clamped_at_both_ends() {
        // Floor: a small `--jobs` must not serialise resolution behind execution.
        assert_eq!(Engine::top_level_spawn_limit(0), 16);
        assert_eq!(Engine::top_level_spawn_limit(1), 16);
        assert_eq!(Engine::top_level_spawn_limit(2), 16);
        // Eight times the execute width in the ordinary range.
        assert_eq!(Engine::top_level_spawn_limit(20), 160);
        // Ceiling: a large `--jobs` must not hand `Semaphore::new` an absurd
        // number, and `saturating_mul` alone would not stop it.
        assert_eq!(Engine::top_level_spawn_limit(usize::MAX), 2048);
    }

    #[tokio::test]
    async fn cancelled_batch_returns_cancelled_not_success() -> anyhow::Result<()> {
        // A cancelled fail-fast batch must abort with CancelledError, not
        // silently report success. The matcher loop stops enqueuing, the
        // JoinSet drains, and the post-drain token check surfaces the abort.
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &[]),
            static_target("//pkg:b", &[], &[]),
        ])?;
        let rs = engine.new_state();
        rs.ctoken().cancel();
        let err = engine
            .clone()
            .result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .err()
            .expect("cancelled fail-fast build must return Err");
        assert!(
            downcast_chain_ref::<CancelledError>(&err).is_some(),
            "expected CancelledError, got: {err:#}"
        );
        Ok(())
    }

    const WALK_BLEW_UP: &str = "matcher walk blew up";
    /// Package listed after the real one, whose `list` is the failing step.
    const LATE_PKG: &str = "zzz";

    /// Reproduces "a provider dies mid-walk, after `Engine::result` already
    /// spawned tasks for the addrs it did yield" — deterministically.
    ///
    /// `get` parks every spawned task inside its `mem_spec` cell (waking only on
    /// cancellation) and counts it in; the `list` of the trailing [`LATE_PKG`]
    /// waits for that count before failing. So by the time the query stream
    /// errors, every spawned task is guaranteed to be parked in a memoizer cell —
    /// which is the state the `JoinSet` must not be dropped in.
    struct GateProvider {
        inner: pluginstatictarget::Provider,
        parked: SArc<AtomicUsize>,
        expect_parked: usize,
        /// Held with **zero** permits until the test hands them out, so a task
        /// that wakes on cancellation cannot finish on its own. That is what makes
        /// the drain observable as an *ordering* rather than a count: while this
        /// is shut, a `result` that is genuinely draining cannot return, and one
        /// that dropped its `JoinSet` returns anyway.
        release: SArc<tokio::sync::Semaphore>,
        /// Parked tasks that were let go — resumed after cancellation *and* after
        /// the release, so their `get` returned instead of being dropped mid-poll.
        resumed: SArc<AtomicUsize>,
    }

    impl crate::engine::provider::Provider for GateProvider {
        fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            self.inner.config(req)
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            if req.package.as_str() != LATE_PKG {
                return self.inner.list(req, ctoken);
            }
            Box::pin(async move {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while self.parked.load(Ordering::SeqCst) < self.expect_parked {
                    if std::time::Instant::now() >= deadline {
                        // Distinct message: the test asserts on WALK_BLEW_UP, so a
                        // gate that never opened fails loudly instead of passing
                        // for the wrong reason.
                        anyhow::bail!("gate timed out before every target parked");
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(anyhow::anyhow!(WALK_BLEW_UP))
            })
        }
        fn list_packages<'a>(
            &'a self,
            req: ListPackagesRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async move {
                let it = self.inner.list_packages(req, ctoken).await?;
                let late = std::iter::once(Ok(ListPackageResponse {
                    pkg: PkgBuf::from(LATE_PKG),
                }));
                Ok(Box::new(it.chain(late)) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async move {
                self.parked.fetch_add(1, Ordering::SeqCst);
                // Park until the request is cancelled, then wait for the test to
                // let go. Both waits matter, and for different regressions: an
                // early return that skips `ctoken().cancel()` never gets past the
                // first, and one that cancels *and then* returns is caught by the
                // second — its tasks are still held here, so `result` returning is
                // proof it abandoned them rather than waiting.
                ctoken.cancelled().await;
                let permit = self.release.acquire().await;
                self.resumed.fetch_add(1, Ordering::SeqCst);
                drop(permit);
                Err(GetError::NotFound)
            })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            self.inner.probe(req, ctoken)
        }
    }

    /// A failing matcher walk must surface its error *through the drain*, not by
    /// returning early. Returning drops the `JoinSet`, so every spawned task is
    /// aborted where it stands: an in-flight target is never told to stop and
    /// never gets to unwind — its child process is not taken through
    /// `interrupt_child`'s SIGINT/grace/SIGKILL, and whatever cleanup its
    /// destructors enqueue lands *after* `result` returned, outside the
    /// `bg_pending` wait the caller uses to know the run is over.
    ///
    /// **The assertion moved, and the old one was vacuous.** This test used to
    /// prove the drain indirectly: the un-polled futures the dropped `JoinSet`
    /// left behind held an `Arc<RequestState>` back into the memoizer that owned
    /// them, that cycle pinned `RequestStateData` forever, and so finding the
    /// request deregistered proved the cycle was never formed. #241 removed the
    /// cycle at the source — an abandoned memoizer cell now evicts itself and
    /// drops its in-flight future — so the request is released either way.
    /// Verified: with `result` restored to the pre-fix early return, the
    /// registry assertion **passes**. It had stopped being able to catch the
    /// regression, while still being able to fail spuriously on a loaded runner
    /// (linux/arm64, CI run 30435613380), which is the worst of both.
    ///
    /// So the drain is now asserted where it happens, and as an **ordering**
    /// rather than a count. `GateProvider::get` parks, waits for cancellation,
    /// and then blocks on a semaphore this test holds shut. A `result` that is
    /// draining is inside `join_next`, waiting on tasks it cannot get — so it
    /// *cannot* return while the gate is shut. One that dropped its `JoinSet` has
    /// nothing to wait for and returns anyway. A resumed-count alone would not
    /// have been enough: the half-fixed shape that cancels the token and *then*
    /// returns early wakes all three tasks, and on a multi-core runner they can
    /// reach the counter before the abort lands.
    ///
    /// The registry check is kept as a bounded wait, downgraded to what it now
    /// covers — that a request carrying real in-flight work is released rather
    /// than leaked. It no longer discriminates this regression; the assertion
    /// above does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failed_matcher_walk_drains_instead_of_dropping_the_joinset() -> anyhow::Result<()> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let targets = vec![
            static_target("//pkg:a", &[], &[]),
            static_target("//pkg:b", &[], &[]),
            static_target("//pkg:c", &[], &[]),
        ];
        let expect_parked = targets.len();
        assert!(
            expect_parked > 0,
            "the fixture must spawn something to drain"
        );
        let parked = SArc::new(AtomicUsize::new(0));
        let resumed = SArc::new(AtomicUsize::new(0));
        // Starts shut. Every parked task blocks here after cancellation, so
        // nothing can finish until this test says so.
        let release = SArc::new(tokio::sync::Semaphore::new(0));
        let inner = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(
            enclose!((parked, resumed, release) move |_| Box::new(GateProvider {
                inner,
                parked,
                expect_parked,
                release,
                resumed,
            })),
        )?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();

        // Driven from a task so the drain can be observed *while it is happening*
        // rather than inferred afterwards.
        let mut run = tokio::spawn(enclose!((engine, rs) async move {
            engine
                .result(
                    rs,
                    &Matcher::PackagePrefix(PkgBuf::from("")),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
        }));

        // The gate in `list` only fails the walk once every target has parked, so
        // reaching this means the walk has blown up (or is about to).
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while parked.load(Ordering::SeqCst) < expect_parked {
            assert!(
                std::time::Instant::now() < deadline,
                "targets never parked, so the walk never failed"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // **The drain, asserted as an ordering rather than a count.** Every
        // spawned task is parked behind `release`, so a `result` that is draining
        // *cannot* return: it is inside `join_next`, waiting for tasks this test
        // is holding. One that dropped its `JoinSet` has nothing to wait for and
        // returns immediately — including the half-fixed shape that cancels the
        // token and *then* returns early, where a bare resumed-count would race
        // the abort and could pass.
        //
        // No wall-clock dependence on the green path: correct code cannot finish
        // in any window, so the timeout always elapses. The window only bounds how
        // long a *broken* build gets, and a broken one returns in microseconds.
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut run)
                .await
                .is_err(),
            "`result` returned while every target it spawned was still parked: it \
             dropped the JoinSet instead of draining it, so those targets were \
             aborted mid-poll rather than told to stop and allowed to unwind"
        );

        release.add_permits(expect_parked);
        let err = run
            .await
            .expect("the result task must not panic")
            .err()
            .expect("a failed matcher walk must return Err");
        assert!(
            format!("{err:#}").contains(WALK_BLEW_UP),
            "the walk failure must be what surfaces, got: {err:#}"
        );

        // Every parked task got to the far side of the gate under its own power.
        // Reads 0 under both regression shapes; it would also read 0 if the
        // memoizer wait ever gained a cancellation race that drops the provider
        // `get` future mid-poll, so a failure here means *either* the JoinSet was
        // dropped *or* that race was introduced.
        let resumed = resumed.load(Ordering::SeqCst);
        assert_eq!(
            resumed,
            expect_parked,
            "{} of {expect_parked} parked targets never resumed, so `result` did \
             not drain them",
            expect_parked - resumed
        );

        drain_bg(rs).await;

        // A weaker invariant than it looks, and deliberately kept anyway: **this
        // no longer discriminates the drain regression** (see the doc comment —
        // with `result` restored to the early return it passes). What it still
        // freezes is that a request carrying real in-flight work — three spawned
        // tasks, a walk task that stopped early, live memoizer cells — is
        // released rather than leaked. Nothing else covers that;
        // `test_request_state_tracking` drops a request that never ran anything.
        //
        // Bounded rather than instantaneous because deregistration is not
        // synchronous with `result` returning: the walk's per-package tasks are
        // detached, not awaited (the comment where `result` waits for the walk
        // task says why — one may be deep inside a whole-package Starlark
        // evaluation, and Ctrl-C must not wait it out), so the runtime releases
        // the `Arc`s they captured at some later point of its choosing. Asserting otherwise is what made this
        // test fail on a loaded linux/arm64 runner while the machinery was working
        // correctly. A genuine leak is permanent, not slow, so the bound needs no
        // tuning.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !engine.requests.lock().expect("requests lock").is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "a RequestStateData was still registered 10s after the last external \
                 Arc to it was released: something is still holding one — a captured \
                 Arc<RequestState> in a task nobody joins, a hook, or a background \
                 job that never finished"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }

    /// The deep `MatchShrug` arm — the one that shrugs *again* at spec level and
    /// so reaches `get_def` + `matcher_target::match_target`.
    ///
    /// This arm is the entire justification for the shape of this walk
    /// (enumeration overlapped, matcher evaluation serial in the consumer), and
    /// the change physically moved it: it used to run inside the per-provider
    /// loop, interleaved with that provider's listing, and now runs after every
    /// provider for a package has listed, while K other packages are mid-`list`.
    /// `label(...)` does not reach it — that resolves at `match_spec` —
    /// so without a `TreeOutputTo` case the deepest path has no coverage at all.
    #[tokio::test]
    async fn query_tree_output_matcher_resolves_through_get_def() -> anyhow::Result<()> {
        // Both targets live in `gen`, so both survive the addr-level cheap
        // reject (which needs the two packages to be prefix-related) and both
        // shrug all the way down. Only `//gen:a`'s codegen tree actually lands
        // in `gen/dst`, and deciding that needs the def, not the spec.
        let engine = engine_with(vec![
            codegen_target("//gen:a", &[], "dst", &[]),
            codegen_target("//gen:b", &[], "other", &[]),
        ])?;
        let rs = engine.new_state();

        let matcher = Matcher::TreeOutputTo(PkgBuf::from("gen/dst"));
        let addrs: Vec<Addr> = SArc::clone(&engine)
            .query(rs, &matcher, Discovery::Complete)
            .try_collect()
            .await?;

        let names: Vec<&str> = addrs.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["a"],
            "only the target whose codegen tree lands in //gen/dst may match"
        );
        Ok(())
    }

    /// The same arm through `EngineProviderExecutor::query` — a second, separately
    /// edited copy of the loop, and the one `pluginquery` actually drives.
    #[tokio::test]
    async fn executor_query_tree_output_matcher_resolves_through_get_def() -> anyhow::Result<()> {
        let engine = engine_with(vec![
            codegen_target("//gen:a", &[], "dst", &[]),
            codegen_target("//gen:b", &[], "other", &[]),
        ])?;
        let rs = engine.new_state();
        let executor = EngineProviderExecutor::new(SArc::downgrade(&engine), SArc::clone(&rs));

        let matcher = Matcher::TreeOutputTo(PkgBuf::from("gen/dst"));
        let addrs = executor.query(&matcher, &[]).await?;

        let names: Vec<&str> = addrs.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a"]);
        Ok(())
    }

    /// Models the `PKG_EVAL_SLOTS` shape: `probe` takes a permit and holds it
    /// across a yield, `get` (reached from the shrug arm) needs one too.
    struct PermitProvider {
        pkgs: Vec<String>,
        slots: SArc<tokio::sync::Semaphore>,
    }

    impl crate::engine::provider::Provider for PermitProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "permit".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            let pkg = req.package.clone();
            if !self.pkgs.iter().any(|p| p == pkg.as_str()) {
                return Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) });
            }
            Box::pin(async move {
                let items: Vec<anyhow::Result<ListResponse>> = vec![Ok(ListResponse::addr_only(
                    Addr::new(pkg, "t".to_string(), Default::default()),
                ))];
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            let items: Vec<anyhow::Result<ListPackageResponse>> = self
                .pkgs
                .iter()
                .map(|p| {
                    Ok(ListPackageResponse {
                        pkg: PkgBuf::from(p.as_str()),
                    })
                })
                .collect();
            Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let slots = SArc::clone(&self.slots);
            let addr = req.addr.clone();
            Box::pin(async move {
                // The consumer's shrug arm lands here and needs a permit —
                // the ones the fan-out is holding.
                let _permit = slots
                    .acquire()
                    .await
                    .map_err(|e| GetError::Other(anyhow::Error::new(e)))?;
                Ok(GetResponse {
                    meta: None,
                    target_spec: TargetSpec {
                        addr,
                        driver: "exec".to_string(),
                        config: Default::default(),
                        ..Default::default()
                    },
                })
            })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            let pkg = req.package.clone();
            if !self.pkgs.iter().any(|p| p == pkg.as_str()) {
                return Box::pin(async { Ok(ProbeResponse { states: vec![] }) });
            }
            let slots = SArc::clone(&self.slots);
            Box::pin(async move {
                // Mirrors `run_pkg`: permit acquired in async-land, then held
                // across a yield point.
                let _permit = slots.acquire().await.context("permit")?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(ProbeResponse { states: vec![] })
            })
        }
    }

    /// The discovery fan-out must not be able to starve its own consumer.
    ///
    /// `pluginbuildfile`'s `probe`/`list` reach `run_pkg`, which holds a
    /// `PKG_EVAL_SLOTS` permit — a global semaphore sized `cores` — across an
    /// await. The consumer of the fan-out then awaits `get_spec`/`get_def` in the
    /// `MatchShrug` arm, which can need a permit for a *different* package. If
    /// the fan-out's futures are only advanced by the consumer polling them, the
    /// permit holders are unpollable exactly while the consumer needs a permit,
    /// and `Semaphore` is FIFO: deadlock.
    ///
    /// Modelled here with the provider's own semaphore rather than
    /// `PKG_EVAL_SLOTS` (which is buildfile-internal): `probe` takes a permit and
    /// holds it across a yield, `get` — reached from the shrug arm via a `Label`
    /// matcher — needs one too, and there are more in-flight packages than
    /// permits. Fails by timing out rather than by assertion, which is the only
    /// honest way to test a deadlock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn discovery_fanout_does_not_starve_the_matcher_consumer() -> anyhow::Result<()> {
        let k = crate::engine::fanout::discovery_concurrency();
        // Fewer permits than the fan-out width, so the fan-out can hold them all.
        let slots = SArc::new(tokio::sync::Semaphore::new((k / 2).max(1)));
        let n = k * 2;
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let pkgs: Vec<String> = (0..n).map(|i| format!("p{i:04}")).collect();
        engine.register_provider(enclose!((slots) move |_| Box::new(PermitProvider {
            pkgs: pkgs.clone(),
            slots: SArc::clone(&slots),
        })))?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        // A `Label` matcher shrugs at `matches_addr` for every candidate, so the
        // consumer awaits `get_spec` — and therefore a permit — between batches.
        let matcher = Matcher::Label("nope".to_string());
        let walk = SArc::clone(&engine)
            .query(rs, &matcher, Discovery::Complete)
            .try_collect::<Vec<Addr>>();

        let addrs = tokio::time::timeout(Duration::from_secs(20), walk)
            .await
            .context(
                "discovery deadlocked: the fan-out held every permit while the \
                 consumer's MatchShrug arm waited for one, and the holders were \
                 only pollable by the consumer",
            )??;
        // No target carries the label, so nothing matches — the point is that it
        // terminated.
        assert!(addrs.is_empty(), "no target has this label, got {addrs:?}");
        Ok(())
    }

    /// The same starvation through `EngineProviderExecutor::query` — a separate
    /// copy of the loop, and the one behind every BUILD-file `query(...)` and
    /// every `//@heph/query:q@expr=` target. It is also the *nested* case: this
    /// walk runs inside `pluginquery::get`, reachable from `Engine::query`'s own
    /// shrug arm, so before the fix an outer walk could deadlock through it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn executor_query_fanout_does_not_starve_its_consumer() -> anyhow::Result<()> {
        let k = crate::engine::fanout::discovery_concurrency();
        let slots = SArc::new(tokio::sync::Semaphore::new((k / 2).max(1)));
        let n = k * 2;
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let pkgs: Vec<String> = (0..n).map(|i| format!("p{i:04}")).collect();
        engine.register_provider(enclose!((slots) move |_| Box::new(PermitProvider {
            pkgs: pkgs.clone(),
            slots: SArc::clone(&slots),
        })))?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();
        let executor = EngineProviderExecutor::new(SArc::downgrade(&engine), rs);

        let matcher = Matcher::Label("nope".to_string());
        let addrs = tokio::time::timeout(Duration::from_secs(20), executor.query(&matcher, &[]))
            .await
            .map_err(|_e| {
                anyhow::anyhow!(
                    "executor discovery deadlocked: the fan-out held every permit \
                     while the consumer's MatchShrug arm waited for one"
                )
            })??;
        assert!(addrs.is_empty(), "no target has this label, got {addrs:?}");
        Ok(())
    }

    /// A `list()` implementation that calls back into `req.executor.query()` —
    /// exactly the reentrant call the `for_list` executor flag exists to catch
    /// (see `EngineProviderExecutor::for_list`). No in-tree provider does this,
    /// but nothing stopped a third-party or out-of-process one from nesting a
    /// second K-wide walk under the one already dispatching this `list()` call,
    /// silently, with no diagnostic. Must fail loudly instead.
    #[tokio::test]
    async fn list_calling_back_into_query_is_rejected() -> anyhow::Result<()> {
        struct ReentrantQueryProvider {
            pkg: String,
        }

        impl crate::engine::provider::Provider for ReentrantQueryProvider {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "reentrant".to_string(),
                })
            }
            fn list<'a>(
                &'a self,
                req: ListRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
            > {
                Box::pin(async move {
                    // Incorrect provider behaviour: calling back into `query()`
                    // from inside `list()`. This must error, not nest.
                    req.executor
                        .query(&Matcher::PackagePrefix(PkgBuf::from("")), &[])
                        .await?;
                    Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
                })
            }
            fn list_packages<'a>(
                &'a self,
                _req: ListPackagesRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<
                    Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>,
                >,
            > {
                let pkg = self.pkg.clone();
                Box::pin(async move {
                    let items: Vec<anyhow::Result<ListPackageResponse>> =
                        vec![Ok(ListPackageResponse {
                            pkg: PkgBuf::from(pkg.as_str()),
                        })];
                    Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
                })
            }
            fn get<'a>(
                &'a self,
                _req: GetRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                _req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
            }
        }

        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(|_| {
            Box::new(ReentrantQueryProvider {
                pkg: "p".to_string(),
            })
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let matcher = Matcher::PackagePrefix(PkgBuf::from(""));
        let err = SArc::clone(&engine)
            .query(rs, &matcher, Discovery::Complete)
            .try_collect::<Vec<Addr>>()
            .await
            .expect_err(
                "a list() that calls back into query() must be rejected, not silently nested",
            );
        assert!(
            format!("{err:#}").contains("Provider::list"),
            "expected the reentrancy error, got: {err:#}"
        );
        Ok(())
    }

    /// The same reentrant `query()`, but issued from a `tokio::spawn`ed task
    /// inside `list()` — the shape a plugin-side runtime gives every provider
    /// body once `list` futures are spawned rather than polled inline.
    ///
    /// This is the case the instance-carried flag exists for: the previous
    /// task-local guard was scoped to the poll chain awaiting `list()`, so a
    /// spawn severed it and the nested walk went undetected. The flag rides on
    /// the executor the provider was handed, so it survives any spawn —
    /// including across the plugin ABI seam, where the guest cannot see host
    /// task-locals even in principle.
    #[tokio::test]
    async fn list_calling_back_into_query_from_spawned_task_is_rejected() -> anyhow::Result<()> {
        struct SpawnedReentrantQueryProvider {
            pkg: String,
        }

        impl crate::engine::provider::Provider for SpawnedReentrantQueryProvider {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "spawned_reentrant".to_string(),
                })
            }
            fn list<'a>(
                &'a self,
                req: ListRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
            > {
                Box::pin(async move {
                    // Incorrect provider behaviour, from a task the host did not
                    // poll into: the guard must still trip.
                    let executor = SArc::clone(&req.executor);
                    tokio::spawn(async move {
                        executor
                            .query(&Matcher::PackagePrefix(PkgBuf::from("")), &[])
                            .await
                    })
                    .await??;
                    Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
                })
            }
            fn list_packages<'a>(
                &'a self,
                _req: ListPackagesRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<
                    Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>,
                >,
            > {
                let pkg = self.pkg.clone();
                Box::pin(async move {
                    let items: Vec<anyhow::Result<ListPackageResponse>> =
                        vec![Ok(ListPackageResponse {
                            pkg: PkgBuf::from(pkg.as_str()),
                        })];
                    Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
                })
            }
            fn get<'a>(
                &'a self,
                _req: GetRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                _req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
            }
        }

        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(|_| {
            Box::new(SpawnedReentrantQueryProvider {
                pkg: "p".to_string(),
            })
        })?;
        let engine = SArc::new(engine);
        let rs = engine.new_state();

        let matcher = Matcher::PackagePrefix(PkgBuf::from(""));
        let err = SArc::clone(&engine)
            .query(rs, &matcher, Discovery::Complete)
            .try_collect::<Vec<Addr>>()
            .await
            .expect_err(
                "a spawned task calling back into query() from list() must be \
                 rejected, not silently nested",
            );
        assert!(
            format!("{err:#}").contains("Provider::list"),
            "expected the reentrancy error, got: {err:#}"
        );
        Ok(())
    }

    /// Cancelling a walk must stop it *starting* packages it has not reached.
    ///
    /// Discovery is overlapped now, so an abandoned walk is abandoned with up to
    /// K package futures in flight. Those cannot be un-started — but everything
    /// behind them can, and must be: without the short-circuit the walk keeps
    /// evaluating whole BUILD files, one per remaining package, for a request
    /// whose answer nobody wants. On a 20k-package workspace that is the entire
    /// workspace evaluated after Ctrl-C.
    ///
    /// The provider counts `list` calls. Slow, non-cancellation-aware packages
    /// hold the fan-out open long enough for the cancel to land mid-walk.
    #[tokio::test]
    async fn cancelling_a_walk_stops_starting_new_packages() -> anyhow::Result<()> {
        struct CountingSlowList {
            pkgs: Vec<String>,
            lists: SArc<AtomicUsize>,
        }

        impl crate::engine::provider::Provider for CountingSlowList {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "slowcount".to_string(),
                })
            }
            fn list<'a>(
                &'a self,
                req: ListRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
            > {
                if !self.pkgs.iter().any(|p| p == req.package.as_str()) {
                    return Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) });
                }
                let lists = SArc::clone(&self.lists);
                Box::pin(async move {
                    lists.fetch_add(1, Ordering::SeqCst);
                    // Deliberately not cancellation-aware: a whole-package
                    // Starlark evaluation does not stop early either.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(Box::new(std::iter::empty()) as Box<_>)
                })
            }
            fn list_packages<'a>(
                &'a self,
                _req: ListPackagesRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<
                'a,
                anyhow::Result<
                    Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>,
                >,
            > {
                let items: Vec<anyhow::Result<ListPackageResponse>> = self
                    .pkgs
                    .iter()
                    .map(|p| {
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from(p.as_str()),
                        })
                    })
                    .collect();
                Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
            }
            fn get<'a>(
                &'a self,
                _req: GetRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                _req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
            }
        }

        let k = crate::engine::fanout::discovery_concurrency();
        // Far more packages than the buffer, so an un-short-circuited walk has
        // plenty left to start after the cancel lands.
        let n = k * 8;
        let root = tempdir()?;
        let lists = SArc::new(AtomicUsize::new(0));
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let pkgs: Vec<String> = (0..n).map(|i| format!("p{i:04}")).collect();
        engine.register_provider(enclose!((lists) move |_| Box::new(CountingSlowList {
            pkgs: pkgs.clone(),
            lists: SArc::clone(&lists),
        })))?;
        let engine = SArc::new(engine);

        let rs = engine.new_state();
        let matcher = Matcher::PackagePrefix(PkgBuf::from(""));
        let stream = SArc::clone(&engine).query(rs.clone(), &matcher, Discovery::Complete);
        tokio::pin!(stream);

        // Let one buffer-load get under way, then cancel and keep draining.
        let drain = async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            rs.ctoken().cancel();
        };
        let consume = async {
            let mut last: Option<anyhow::Error> = None;
            while let Some(item) = stream.next().await {
                if let Err(e) = item {
                    last = Some(e);
                }
            }
            last
        };
        let (err, ()) = tokio::join!(consume, drain);

        let started = lists.load(Ordering::SeqCst);
        assert!(
            started < n,
            "a cancelled walk must stop starting packages: it listed {started} of {n}"
        );
        // And it must *say so*. Returning `Ok(vec![])` for the packages it
        // skipped would let the walk complete normally with a short answer —
        // and that answer becomes `pluginquery`'s `deps`, folded in order into
        // `plugingroup`'s def hash. A Ctrl-C during discovery would then write a
        // cache entry keyed on a graph whose size depends on when the cancel
        // landed, and that entry outlives the run that was abandoned.
        let err = err.expect("a cancelled walk must surface an error, not a short answer");
        assert!(
            downcast_chain_ref::<CancelledError>(&err).is_some(),
            "expected CancelledError, got: {err:#}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fail_fast_failure_signals_cancellation_to_siblings() -> anyhow::Result<()> {
        // The user contract: a fail-fast failure does not short-circuit the
        // JoinSet. It signals every other in-flight target to stop (cancels
        // the request token → broadcasts SIGINT) and drains, then surfaces the
        // error. We assert the signal was sent (token cancelled) and the build
        // still returned the failure.
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &["//missing:x"]),
            static_target("//pkg:b", &[], &[]),
            static_target("//pkg:c", &[], &[]),
        ])?;
        let rs = engine.new_state();
        let token = rs.ctoken().clone();
        let res = engine
            .clone()
            .result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        assert!(res.is_err(), "fail_fast must surface the failure");
        assert!(
            token.is_cancelled(),
            "fail_fast failure must signal stop to in-flight siblings"
        );
        Ok(())
    }

    #[tokio::test]
    async fn result_fail_fast_off_collects_all_target_failures() -> anyhow::Result<()> {
        // Same setup, fail_fast=false. Every target must be attempted and
        // every per-target error must surface in BatchResult.errors keyed by
        // its own addr — no error is dropped, no early bail.
        let engine = engine_with(vec![
            static_target("//pkg:a", &[], &["//missing:x"]),
            static_target("//pkg:b", &[], &["//missing:y"]),
            static_target("//pkg:c", &[], &["//missing:z"]),
        ])?;
        let rs = engine.new_state_with_fail_fast(false);
        let batch = engine
            .clone()
            .result(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        assert!(batch.ok.is_empty(), "no targets should have succeeded");
        assert_eq!(batch.errors.len(), 3, "expected 3 per-target errors");

        let mut addr_names: Vec<String> =
            batch.errors.iter().map(|(a, _)| a.name.clone()).collect();
        addr_names.sort();
        assert_eq!(addr_names, vec!["a", "b", "c"]);
        Ok(())
    }

    #[tokio::test]
    async fn nested_fail_fast_off_records_aggregated_input_failures() -> anyhow::Result<()> {
        // A parent target with multiple bad inputs (each referencing a missing
        // target). Input *def* resolution happens in link/meta via get_def — not
        // result_addr — so the missing targets never get per-dep registry
        // entries. With fail_fast=false the fanout drives every input to
        // completion and aggregates into a MultiError of unrecorded causes; that
        // aggregation is recorded once against the parent (whose input-resolution
        // work failed), preserving every broken input. The direct caller gets the
        // rich diagnostic via boundary surfacing, never the bare marker.
        use crate::engine::error::{TargetFailure, UpstreamFailed};

        let engine = engine_with(vec![static_target(
            "//pkg:parent",
            &[],
            &["//missing:a", "//missing:b"],
        )])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:parent")?;
        let rs = engine.new_state_with_fail_fast(false);
        let res = engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        let err = res.err().expect("parent must fail");
        assert!(
            downcast_chain_ref::<UpstreamFailed>(&err).is_none(),
            "top-level error must be surfaced as the rich cause, not the marker: {err:#}"
        );
        let surfaced = downcast_chain_ref::<TargetFailure>(&err)
            .expect("expected a surfaced TargetFailure at the boundary");
        // The aggregate's members are the record's causes (D7b).
        let rendered = format!("{err:#}\n{}", surfaced.record.causes.join("\n"));
        assert!(
            rendered.contains("missing:a") && rendered.contains("missing:b"),
            "the surfaced failure must list every broken input, got: {rendered}"
        );

        let failures = rs.take_failures();
        assert_eq!(
            failures.len(),
            1,
            "the aggregation is recorded once (against the parent), not duplicated per dep"
        );
        assert_eq!(failures[0].addr.format(), "//pkg:parent");
        Ok(())
    }

    #[tokio::test]
    async fn diamond_failure_recorded_once_at_root() -> anyhow::Result<()> {
        // top → leaf1, leaf2 → base; base fails (its own work errors). Both
        // leaves and top are collateral (they failed only because base did) and
        // must NOT be recorded — only the root cause `base`, exactly once.
        // (The lib harness can't spawn subprocesses, so base fails at exec spawn;
        // the dedup contract is what this exercises — see the e2e suite for real
        // process failures.)
        use crate::engine::error::TargetFailure;

        let engine = engine_with(vec![
            run_target("//d:base", &[], "exit 1"),
            run_target("//d:leaf1", &["//d:base"], "true"),
            run_target("//d:leaf2", &["//d:base"], "true"),
            run_target("//d:top", &["//d:leaf1", "//d:leaf2"], "true"),
        ])?;
        let addr = hmodel::htaddr::parse_addr("//d:top")?;
        let rs = engine.new_state();
        let err = engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .err()
            .expect("top must fail");

        let failures = rs.take_failures();
        assert_eq!(
            failures.len(),
            1,
            "only the root cause is recorded, not the collateral leaves/top"
        );
        assert_eq!(failures[0].addr.format(), "//d:base");
        // base is recorded as its OWN failure (a genuine cause, not a marker).
        let message = &failures[0].record.diagnostic.message;
        assert!(
            !message.contains("dependency failed"),
            "root cause must be a genuine failure, not an UpstreamFailed marker: {message}"
        );
        // The boundary surfaces a rich diagnostic to the direct caller.
        assert!(downcast_chain_ref::<TargetFailure>(&err).is_some());
        Ok(())
    }

    /// Deeply nested transparent groups complete on a 2 MiB stack.
    ///
    /// Transparent targets are inlined BEFORE the memoizer (`result_addr`'s
    /// group path recurses via `#[async_recursion]` without a task hop), so
    /// their descent is the one place a poll still nests one frame per level
    /// after the task-cell flip. Group frames are boxed and small (~KBs, not
    /// the ~100KiB memoized frames), but "small enough" is measured here, on
    /// a pinned 2 MiB thread — this is the gate that lets `GrowStack` go.
    #[test]
    fn deep_transparent_group_chain_completes_on_a_2mib_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async {
                    const N: usize = 300;
                    // g0 → g1 → … → g299 → leaf, every gN a transparent group
                    // of one member (a *name*, inlined without a task hop).
                    let mut targets = Vec::with_capacity(N + 1);
                    for i in 0..N {
                        targets.push(pluginstatictarget::Target {
                            addr: format!("//chain:g{i}"),
                            driver: "group".to_string(),
                            raw_config: HashMap::from([(
                                "deps".to_string(),
                                hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                                    format!("//chain:g{}", i + 1),
                                )]),
                            )]),
                            ..Default::default()
                        });
                    }
                    targets.push(run_target(&format!("//chain:g{N}"), &[], "true"));
                    let (engine, _home) = engine_with_home(targets).expect("engine");
                    let head = hmodel::htaddr::parse_addr("//chain:g0").expect("addr");
                    let rs = engine.new_state();
                    engine
                        .clone()
                        .result_addr(rs, &head, OutputMatcher::All, &ResultOptions::default())
                        .await
                        .expect("group chain resolves");
                });
            })
            .expect("spawn group-chain thread")
            .join()
            .expect("group-chain thread panicked");
    }

    /// A deep, fully-warm descent completes on a 2 MiB stack.
    ///
    /// The poll-cell model descended a warm chain synchronously in one poll
    /// (~100 KiB per level — the overflow `GrowStack` exists for). With
    /// task-backed request memoizers every level is its own task, so per-poll
    /// stack depth is O(1) regardless of graph depth. Pinned to a 2 MiB
    /// thread (explicitly, because `RUST_MIN_STACK` makes the default
    /// unfalsifiable) so a regression back to deep synchronous polling fails
    /// here rather than on a user's monorepo. This is the regression gate for
    /// deleting `GrowStack`.
    #[test]
    fn deep_warm_chain_completes_on_a_2mib_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async {
                    const N: usize = 200;
                    let addrs: Vec<String> = (0..N).map(|i| format!("//chain:a{i}")).collect();
                    let mut targets = Vec::with_capacity(N);
                    for i in 0..N {
                        if i + 1 < N {
                            targets.push(run_target(&addrs[i], &[addrs[i + 1].as_str()], "true"));
                        } else {
                            targets.push(run_target(&addrs[i], &[], "true"));
                        }
                    }
                    // `engine_with_home`: the TempDir must outlive both runs —
                    // the warm run reads the lock dir and cache under it.
                    let (engine, _home) = engine_with_home(targets).expect("engine");
                    let head = hmodel::htaddr::parse_addr(&addrs[0]).expect("addr");

                    // Cold run populates the local cache.
                    let rs = engine.new_state();
                    engine
                        .clone()
                        .result_addr(rs, &head, OutputMatcher::All, &ResultOptions::default())
                        .await
                        .expect("cold run");

                    // Warm run, fresh request state: the full-hit descent that
                    // used to be one synchronous poll per chain.
                    let rs = engine.new_state();
                    engine
                        .clone()
                        .result_addr(rs, &head, OutputMatcher::All, &ResultOptions::default())
                        .await
                        .expect("warm run");
                });
            })
            .expect("spawn deep-chain thread")
            .join()
            .expect("deep-chain thread panicked");
    }

    #[test]
    fn deep_chain_failure_has_bounded_error_depth() {
        // A linear chain a0→a1→…→aN where only the tail fails. The error
        // propagated to the caller must NOT accumulate one frame per hop — each
        // collateral hop replaces (never wraps) its incoming error with a fresh
        // marker, so the chain stays O(1). Proven by comparing two very different
        // chain lengths: the surfaced error's depth must be identical, and only
        // the tail is recorded.
        //
        // Run on a large-stack thread with its own runtime: the engine's `meta`
        // walk recurses once per hop and overflows the 2MB default test stack
        // well before the depths exercised here.
        use crate::engine::error::TargetFailure;

        std::thread::Builder::new()
            .stack_size(256 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async {
                    async fn run_chain(n: usize) -> (usize, usize, String) {
                        let addrs: Vec<String> =
                            (0..n).map(|i| format!("//chain:a{i}")).collect();
                        let mut targets = Vec::with_capacity(n);
                        for i in 0..n {
                            if i + 1 < n {
                                targets
                                    .push(run_target(&addrs[i], &[addrs[i + 1].as_str()], "true"));
                            } else {
                                targets.push(run_target(&addrs[i], &[], "exit 1"));
                            }
                        }
                        let engine = engine_with(targets).expect("engine");
                        let head = hmodel::htaddr::parse_addr(&addrs[0]).expect("addr");
                        let rs = engine.new_state();
                        let err = engine
                            .clone()
                            .result_addr(
                                rs.clone(),
                                &head,
                                OutputMatcher::All,
                                &ResultOptions::default(),
                            )
                            .await
                            .err()
                            .expect("head must fail");
                        assert!(downcast_chain_ref::<TargetFailure>(&err).is_some());
                        let failures = rs.take_failures();
                        (
                            failures.len(),
                            err.chain().count(),
                            failures.first().map(|f| f.addr.format()).unwrap_or_default(),
                        )
                    }

                    let (rec_short, depth_short, root_short) = run_chain(10).await;
                    let (rec_long, depth_long, root_long) = run_chain(200).await;

                    assert_eq!(rec_short, 1, "one recorded root cause regardless of length");
                    assert_eq!(rec_long, 1, "one recorded root cause regardless of length");
                    assert_eq!(root_short, "//chain:a9");
                    assert_eq!(root_long, "//chain:a199");
                    assert_eq!(
                        depth_short, depth_long,
                        "error chain depth must be O(1) — independent of graph depth ({depth_short} vs {depth_long})"
                    );
                    assert!(
                        depth_long < 10,
                        "surfaced error must be a shallow chain, got {depth_long}"
                    );
                });
            })
            .expect("spawn")
            .join()
            .expect("join");
    }

    #[tokio::test]
    async fn classify_attaches_process_log_tail_to_recorded_failure() -> anyhow::Result<()> {
        // When a target's own failure carries a `ProcessFailed` (anywhere in the
        // chain), the recorded `TargetFailure` must surface its log tail. Driven
        // directly through `classify_failure` so it's deterministic and doesn't
        // depend on spawning a real subprocess (the lib harness can't; the e2e
        // suite covers the live path). `last_n_lines` itself is unit-tested in
        // `engine::error`.
        use crate::engine::error::UpstreamFailed;

        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        // A 1012-line log, default tail of 1000 → lines 13..=1012 with
        // start_line 13.
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        let full: String = (1..=1012).map(|i| format!("line{i}\n")).collect();
        std::fs::write(&log_path, &full)?;

        let e = process_failed_with_log(&log_path).context("driver run");
        let e = slotted(&engine, &rs, &addr, dir.path(), e)
            .await
            .context("execute //pkg:a");

        let out = classify_failure(&rs, &addr, e);
        // Own failure → cheap marker propagated upward.
        assert!(downcast_chain_ref::<UpstreamFailed>(&out).is_some());
        // …and the rich record carries the last 1000 lines read from the log
        // file, tagged with the real starting line number.
        let recorded = rs.get_failure(&addr).expect("failure must be recorded");
        let tail = recorded_tail(&recorded).expect("log tail");
        let want: Vec<String> = (13..=1012).map(|i| format!("line{i}")).collect();
        assert_eq!(tail.text, want.join("\n"));
        assert_eq!(tail.start_line, 13);
        assert!(!recorded.streamed, "nothing said the output streamed");
        Ok(())
    }

    /// A target whose output streamed to the terminal keeps its log, its tail
    /// and its log path (D6.1): the fact that it streamed rides beside them,
    /// on the recorded failure and on `ResultEnd`, and a renderer decides what
    /// to show. Who got the terminal plays no part; only the slot's
    /// `streamed`, which the run recorded from the bytes its wrapper wrote.
    #[tokio::test]
    async fn classify_keeps_log_tail_of_a_streamed_target() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "line9\nline10\n")?;

        let e = process_failed_with_log(&log_path);
        let slot = engine
            .failure_slots
            .fill(crate::engine::failure_slot::Fill {
                addr: &addr,
                hashin: "h",
                roots: vec![dir.path().to_path_buf()],
                err: &e,
                lines: rs.log_tail_lines(),
                material: false,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await
            .with_streamed(true);
        let e = e.context(slot).context("execute //pkg:a");

        let detail = crate::engine::event::ErrorDetail::from_error(&e);
        let end = result_end_event(&rs, &addr, Some(detail), EndBlame::Unknown, Some(true));
        let crate::engine::event::BuildEventKind::ResultEnd {
            log_tail,
            left_behind,
            ..
        } = end
        else {
            panic!("not a ResultEnd: {end:?}");
        };
        assert!(log_tail.is_none(), "ResultEnd never carries the text (P13)");
        assert!(
            left_behind.and_then(|l| l.log_path).is_some(),
            "and keeps the log's path"
        );

        let _ = classify_failure(&rs, &addr, e);
        let recorded = rs.get_failure(&addr).expect("failure must be recorded");
        let tail = recorded_tail(&recorded).expect("the tail is kept");
        assert_eq!(tail.text, "line9\nline10");
        assert_eq!(tail.start_line, 1);
        assert!(recorded.streamed, "the recorded failure says it streamed");
        assert!(
            recorded.left_behind().log_path.is_some(),
            "the path is kept"
        );
        Ok(())
    }

    /// A recorded failure's log tail as a renderer reads it: through its
    /// record's reference (the in-memory tail, else the slot's file).
    fn recorded_tail(f: &TargetFailure) -> Option<hcore::failure_log::LogTail> {
        hcore::failure_log::read_tail(
            f.record.log.as_ref()?,
            hcore::failure_log::TAIL_LINES_CAP,
            hcore::failure_log::TAIL_MAX_BYTES,
        )
    }

    /// A `ProcessFailed` with the run log at `path` attached, as a driver
    /// returns it.
    fn process_failed_with_log(path: &std::path::Path) -> anyhow::Error {
        hplugin::error::with_failure_artifacts(
            crate::engine::error::ProcessFailed::new("exit status: 1", None).into(),
            vec![hplugin::error::log_file_artifact(path).expect("utf-8 path")],
        )
    }

    /// `e` as `execute`'s failure arm leaves it: its log kept in `addr`'s slot,
    /// and the slot on the chain. `sandbox` is where the log may be.
    async fn slotted(
        engine: &Engine,
        rs: &RequestState,
        addr: &Addr,
        sandbox: &std::path::Path,
        e: anyhow::Error,
    ) -> anyhow::Error {
        let slot = engine
            .failure_slots
            .fill(crate::engine::failure_slot::Fill {
                addr,
                hashin: "h",
                roots: vec![sandbox.to_path_buf()],
                err: &e,
                lines: rs.log_tail_lines(),
                material: false,
                fixes: None,
                keep_log: true,
                scrub: Default::default(),
            })
            .await;
        e.context(slot)
    }

    /// `classify_failure` reads the slot's copy, not the driver's file: once
    /// the slot is filled, the driver's log can change or go and the tail
    /// stays what the run wrote. With no slot on the chain there is no tail,
    /// whatever `Log` artifact the error carries.
    #[tokio::test]
    async fn classify_reads_failure_slot_log() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "what the run wrote\n")?;

        let e = slotted(
            &engine,
            &rs,
            &addr,
            dir.path(),
            process_failed_with_log(&log_path),
        )
        .await;
        std::fs::write(&log_path, "rewritten later\n")?;
        let _ = classify_failure(&rs, &addr, e);
        let recorded = rs.get_failure(&addr).expect("recorded");
        assert_eq!(
            recorded_tail(&recorded).map(|t| t.text),
            Some("what the run wrote".to_owned())
        );
        let path = recorded
            .log
            .as_ref()
            .and_then(|l| l.path())
            .expect("slot path");
        assert!(path.starts_with(engine.home.join("failures")), "{path:?}");

        let rs = engine.new_state();
        let _ = classify_failure(&rs, &addr, process_failed_with_log(&log_path));
        let recorded = rs.get_failure(&addr).expect("recorded");
        assert!(recorded_tail(&recorded).is_none() && recorded.log.is_none());
        Ok(())
    }

    /// A fresh claim's `diagnostic.json` lands in the background, counted on
    /// the request's `bg_pending` from the moment the claim is won: the
    /// process, which waits for that count, never exits before it lands.
    /// It joins the slot the run filled, under that fill's id, and the
    /// record names the log by the same id.
    #[tokio::test]
    async fn process_waits_for_the_write() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "one\ntwo\n")?;
        let e = slotted(
            &engine,
            &rs,
            &addr,
            dir.path(),
            process_failed_with_log(&log_path),
        )
        .await;
        let slot = engine.failure_slots.slot_dir(&addr);
        let _ = classify_failure(&rs, &addr, e);
        // Nothing has yielded since the claim: the write is registered, not
        // done.
        assert!(rs.bg_pending().load(Ordering::Acquire) > 0);
        assert!(!slot.join(hcore::failure_log::DIAGNOSTIC).exists());

        rs.bg_pending().wait_drained().await;
        let diag = hcore::failure_log::read_diagnostic(&slot).expect("diagnostic.json");
        assert_eq!(diag.diagnostic.addr.as_deref(), Some("//pkg:a"));
        assert!(diag.log.is_none(), "the log is the slot's own file");
        let recorded = rs.get_failure(&addr).expect("recorded");
        let log = recorded.record.log.as_ref().expect("log ref");
        let manifest = engine.failure_slots.read(&addr).expect("slot");
        assert_eq!(log.fill_id, manifest.fill_id);
        assert_eq!(log.lines, 2);
        assert_eq!(engine.failure_slots.fills(), 1, "a diagnostic is no fill");
        Ok(())
    }

    /// A failure before the run (no slot on the chain) gets a slot of its
    /// own, and a clear of it that comes right after the claim waits for the
    /// write and then removes it: the write never lands after the clear.
    #[tokio::test]
    async fn clear_waits_for_a_pending_write() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let slot = engine.failure_slots.slot_dir(&addr);

        // The control: left alone, the write builds the slot.
        let rs = engine.new_state();
        let _ = classify_failure(&rs, &addr, anyhow::anyhow!("def failed"));
        engine.failure_slots.writes_drained().await;
        let manifest = engine.failure_slots.read(&addr).expect("a pre-run slot");
        assert_eq!(manifest.hashin, None);
        assert!(!slot.join(hcore::failure_log::LOG).exists());
        let diag = hcore::failure_log::read_diagnostic(&slot).expect("diagnostic.json");
        assert!(diag.diagnostic.message.contains("def failed"), "{diag:?}");
        engine.failure_slots.clear(&addr, || None).await;
        assert!(!slot.exists());

        // An engine that has listed `failures/` (empty) and has not seen the
        // write land: the clear must still wait for it.
        let rs = engine.new_state();
        let _ = classify_failure(&rs, &addr, anyhow::anyhow!("def failed again"));
        engine.failure_slots.clear(&addr, || None).await;
        engine.failure_slots.writes_drained().await;
        assert!(!slot.exists(), "the write landed after the clear");
        Ok(())
    }

    /// A fill of the slot that comes right after a claim's write waits for
    /// it: the slot left is the fill's, never the write's over it.
    #[tokio::test]
    async fn fill_waits_for_a_pending_write() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "the run\n")?;

        let rs = engine.new_state();
        let _ = classify_failure(&rs, &addr, anyhow::anyhow!("def failed"));
        let e = slotted(
            &engine,
            &engine.new_state(),
            &addr,
            dir.path(),
            process_failed_with_log(&log_path),
        )
        .await;
        engine.failure_slots.writes_drained().await;
        let fill = downcast_chain_ref::<crate::engine::failure_slot::FailureSlot>(&e)
            .and_then(|s| s.fill_id.clone())
            .expect("the fill's id");
        let slot = engine.failure_slots.slot_dir(&addr);
        let manifest = engine.failure_slots.read(&addr).expect("slot");
        assert_eq!(manifest.fill_id.as_deref(), Some(fill.as_str()));
        assert_eq!(
            std::fs::read_to_string(slot.join(hcore::failure_log::LOG))?,
            "the run\n"
        );
        assert!(
            hcore::failure_log::read_diagnostic(&slot).is_none(),
            "the write's diagnostic is not the fill's"
        );
        Ok(())
    }

    /// The recorded failure's `outputs` is the slot's `out/` when the run's
    /// `failure_out` was kept, and absent with no slot on the chain.
    #[tokio::test]
    async fn classify_reads_failure_slot_out() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let sandbox = tempfile::tempdir().expect("tempdir");
        let tar_path = sandbox.path().join("failureout.tar");
        let mut tar = hcore::hartifactcontent::tar::TarPacker::new();
        tar.create_raw(b"<html>".to_vec(), "pkg/report/index.html", false);
        tar.pack(std::fs::File::create(&tar_path)?)?;
        let tar_path = tar_path.to_str().expect("utf-8").to_owned();
        let failed = || {
            let mut kept = hplugin::error::failure_out_artifact(tar_path.clone(), String::new());
            // Read twice below: the driver keeps it.
            if let hplugin::driver::outputartifact::Content::TarPath(t) = &mut kept.content {
                t.owned = false;
            }
            hplugin::error::with_failure_artifacts(anyhow::anyhow!("exit 1"), vec![kept])
        };

        let e = slotted(&engine, &rs, &addr, sandbox.path(), failed()).await;
        let _ = classify_failure(&rs, &addr, e);
        let recorded = rs.get_failure(&addr).expect("recorded");
        let out = recorded.outputs.clone().expect("outputs");
        assert_eq!(out, engine.failure_slots.slot_dir(&addr).join("out"));
        assert!(out.join("pkg/report/index.html").is_file());

        let rs = engine.new_state();
        let _ = classify_failure(&rs, &addr, failed());
        assert!(rs.get_failure(&addr).expect("recorded").outputs.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn classify_reads_the_log_tail_of_a_remote_process_failure() -> anyhow::Result<()> {
        // A cdylib driver's failure crosses the seam as a `RemoteProcessFailed`
        // with its log artifact rebuilt beside it; the box renders that log's
        // tail exactly as for an in-process `ProcessFailed`, even with non-UTF-8
        // bytes in it.
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, b"#1 building\n\xff\nERROR: failed to solve\n")?;

        let e = hplugin::error::with_failure_artifacts(
            anyhow::Error::new(hplugin::error::RemoteProcessFailed::new(
                "image build failed: process exited with status 1".into(),
                hplugin::error::Exit::Code(1),
            )),
            vec![hplugin::error::log_file_artifact(&log_path).expect("utf-8 path")],
        )
        .context("driver run");
        let e = slotted(&engine, &rs, &addr, dir.path(), e).await;

        // The status `ResultEnd` carries, and the code `run --json` reports
        // as `exit_code`, read structured rather than parsed from the text.
        let detail = crate::engine::event::ErrorDetail::from_error(&e);
        assert_eq!(detail.exit_status.as_deref(), Some("exit status: 1"));
        let end = result_end_event(&rs, &addr, Some(detail), EndBlame::Unknown, None);
        let crate::engine::event::BuildEventKind::ResultEnd { exit_code, .. } = end else {
            panic!("not a ResultEnd: {end:?}");
        };
        assert_eq!(exit_code, Some(1));

        let _ = classify_failure(&rs, &addr, e);
        let recorded = rs.get_failure(&addr).expect("failure must be recorded");
        let tail = recorded_tail(&recorded).expect("the remote log's tail");
        assert_eq!(
            tail.text, "#1 building\n\u{fffd}\nERROR: failed to solve",
            "the stray byte is replaced, the tail kept"
        );
        assert_eq!(tail.start_line, 1);

        // A status is spelled alike on both sides of the seam: std's own
        // display of a local child (`signal: 9 (SIGKILL)`, maybe `(core
        // dumped)`) does not leak into the field.
        use std::os::unix::process::ExitStatusExt as _;
        for (raw, exit, status, code) in [
            (
                3 << 8,
                hplugin::error::Exit::Code(3),
                "exit status: 3",
                Some(3),
            ),
            (9, hplugin::error::Exit::Signal(9), "signal: 9", None),
            (0x80 | 6, hplugin::error::Exit::Signal(6), "signal: 6", None),
        ] {
            let local = anyhow::Error::new(hplugin::error::ProcessFailed::from_status(
                std::process::ExitStatus::from_raw(raw),
            ));
            let remote = anyhow::Error::new(hplugin::error::RemoteProcessFailed::new(
                "failed".into(),
                exit,
            ));
            for e in [local, remote] {
                let d = crate::engine::event::ErrorDetail::from_error(&e);
                assert_eq!(d.exit_status.as_deref(), Some(status), "{e:#}");
                assert_eq!(d.exit_code, code, "{e:#}");
            }
        }
        Ok(())
    }

    /// The failure's artifacts are found under the layers the engine puts on
    /// an error on its way up: contexts, and a memoizer's shared wrapper (an
    /// `Arc` with more than one holder), more than once.
    #[tokio::test]
    async fn failure_artifacts_found_through_memoizer_wrapper() -> anyhow::Result<()> {
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "the tool said why\n")?;

        let inner = process_failed_with_log(&log_path).context("driver run");
        let inner = Arc::new(slotted(&engine, &rs, &addr, dir.path(), inner).await);
        let once = hcore::hmemoizer::unwrap_arc_err(Arc::clone(&inner)).context("execute //pkg:a");
        let outer = Arc::new(once);
        let e = hcore::hmemoizer::unwrap_arc_err(Arc::clone(&outer)).context("result //pkg:a");
        // Not findable by a plain chain walk: the reason for the accessor.
        assert!(
            e.chain()
                .find_map(|c| c.downcast_ref::<hplugin::error::FailureArtifacts>())
                .is_none()
        );
        assert!(hplugin::error::failure_artifacts(&e).is_some());
        assert!(!hcore::hmemoizer::chain_message(&e).contains(": :"));

        let _ = classify_failure(&rs, &addr, e);
        let recorded = rs.get_failure(&addr).expect("failure must be recorded");
        let tail = recorded_tail(&recorded).expect("the tail, through the wrappers");
        assert_eq!(tail.text, "the tool said why");
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_is_not_recorded_as_failure() -> anyhow::Result<()> {
        // A pre-cancelled request bails with CancelledError before doing work;
        // cancellation is not a target failure and must not be recorded.
        let engine = engine_with(vec![static_target("//pkg:a", &[], &[])])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let rs = engine.new_state();
        rs.ctoken().cancel();
        let err = engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .err()
            .expect("cancelled request must fail");
        assert!(downcast_chain_ref::<CancelledError>(&err).is_some());
        assert!(
            rs.take_failures().is_empty(),
            "cancellation must not be recorded as a failure"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cycle_detection_returns_typed_cycle_error() -> anyhow::Result<()> {
        let root = tempdir()?;
        let engine = Arc::new(Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?);
        let addr = Addr::new(PkgBuf::from("p"), "t".to_string(), Default::default());
        // Pre-populate dag with addr→addr already there is overkill; just call result_addr
        // twice with the same parent set, but result_addr sets parent via with_parent so the
        // second invocation inside the same parent chain triggers cycle. Simulate by manually
        // making addr the parent before calling result_addr(addr).
        let rs = engine.new_state().with_parent(addr.clone());
        let result = engine
            .clone()
            .result_addr(rs, &addr, OutputMatcher::None, &ResultOptions::default())
            .await;
        assert!(result.is_err(), "expected cycle error");
        let err = result.err().unwrap();
        assert!(
            err.downcast_ref::<CycleError>().is_some(),
            "expected CycleError, got: {err:#}"
        );
        Ok(())
    }

    use crate::engine::event::{BuildEvent, BuildEventKind};

    fn static_target_run(addr: &str, run: &str) -> pluginstatictarget::Target {
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some(run.to_string()),
            out: HashMap::new(),
            codegen: None,
            deps: HashMap::new(),
            labels: vec![],
            ..Default::default()
        }
    }

    /// [`engine_with_home`] with an explicit `parallelism`, and targets built
    /// from the resulting `fan_out` — so a test can size a selection against
    /// [`Engine::top_level_spawn_limit`] without hardcoding the machine.
    fn engine_with_parallelism(
        parallelism: usize,
        targets: impl FnOnce(usize) -> Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: Some(parallelism),
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets(engine.fan_out))?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok((Arc::new(engine), root))
    }

    /// Engine + the `TempDir` backing its `home`/cache. The caller must hold the
    /// returned `TempDir` alive for the duration of the test so the on-disk cache
    /// survives across resolves (warm-cache assertions read it back).
    fn engine_with_home(
        targets: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok((Arc::new(engine), root))
    }

    /// How many collected events match `pred`. Cache hit/miss assertions want a
    /// *count*, not an `any` — the bug these tests pin was one event emitted
    /// twice for one target, which every `any` in the suite happily accepted.
    fn count_kind(events: &[BuildEvent], pred: impl Fn(&BuildEventKind) -> bool) -> usize {
        events.iter().filter(|e| pred(&e.kind)).count()
    }

    /// How many times `addr` started executing in `events`.
    fn executions(events: &[BuildEvent], addr: &str) -> usize {
        count_kind(
            events,
            |e| matches!(e, BuildEventKind::ExecuteStart { addr: a, .. } if a == addr),
        )
    }

    /// Resolve `addr` with a fresh event-collecting `RequestState`, then drop the
    /// state (closing the sender) and drain every emitted event.
    async fn resolve_collecting_events(
        engine: &Arc<Engine>,
        addr: &Addr,
    ) -> (anyhow::Result<Arc<EResult>>, Vec<BuildEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let res = engine
            .clone()
            .result_addr(
                rs.clone(),
                addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        drop(rs);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        (res, events)
    }

    #[tokio::test]
    async fn emits_result_execute_and_cache_miss_for_fresh_target() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("fresh target must resolve");

        assert!(
            events.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ResultStart { addr } if addr == "//pkg:a")
            ),
            "expected ResultStart, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::ExecuteStart { addr, driver, cache, .. }
                    if addr == "//pkg:a" && driver == "exec" && *cache
            )),
            "expected ExecuteStart{{driver:exec, cache:true}}, got {events:?}"
        );
        // Exactly one: the optimistic probe under the read lock stays silent on a
        // miss, and only the settled re-check under the write lock emits — a cold
        // target must not count as two misses in the hit/miss stats.
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::LocalCacheMiss { addr } if addr == "//pkg:a")
            ),
            1,
            "expected exactly one LocalCacheMiss, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::ExecuteEnd { addr, error: None } if addr == "//pkg:a"
            )),
            "expected ExecuteEnd{{error:None}}, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::ResultEnd { addr: a, error: None, .. } if *a == addr
            )),
            "expected ResultEnd{{error:None}}, got {events:?}"
        );

        // Server-stamped: every event carries a non-zero wall-clock timestamp.
        for e in &events {
            assert!(e.at_unix_ms > 0, "event missing at_unix_ms stamp: {e:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn single_target_result_addr_announces_max_workers_once() -> anyhow::Result<()> {
        // Regression: `run` of a single addr calls `result_addr` directly,
        // bypassing `Engine::result`. The RequestConfig announcement must still fire
        // (so the TUI paints the worker indicator), and exactly once.
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("fresh target must resolve");

        let max_workers: Vec<usize> = events
            .iter()
            .filter_map(|e| match &e.kind {
                BuildEventKind::RequestConfig { max_workers, .. } => Some(*max_workers),
                _ => None,
            })
            .collect();
        assert_eq!(
            max_workers.len(),
            1,
            "expected exactly one RequestConfig event, got {events:?}"
        );
        assert!(max_workers[0] >= 1, "worker count must be positive");
        Ok(())
    }

    /// STAGE-18: `announce_request`, called as a request starts, sends its
    /// `RequestConfig` before anything resolves: the entrypoint lookup `run`
    /// makes first (a spec and a def, as slow as the provider) sends no
    /// event of its own, so this is what a client's clock counts from. The
    /// `result` call's own announcement is then a no-op.
    #[tokio::test]
    async fn announce_request_comes_before_resolution() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));

        engine.announce_request(&rs, false);
        let first = rx.try_recv().expect("an event before any lookup");
        assert!(
            matches!(first.kind, BuildEventKind::RequestConfig { .. }),
            "{first:?}"
        );
        assert!(!engine.is_entrypoint(&rs, &addr).await?);
        Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drop(rs);
        let mut rest = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            rest.push(ev);
        }
        assert!(
            !rest
                .iter()
                .any(|e| matches!(e.kind, BuildEventKind::RequestConfig { .. })),
            "announced once: {rest:?}"
        );
        assert!(
            rest.iter().all(|e| e.at_unix_ms >= first.at_unix_ms),
            "{rest:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn warm_cache_emits_local_cache_hit_and_no_execute() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        // First resolve populates the cache (same engine ⇒ same home/cache).
        let (first, _) = resolve_collecting_events(&engine, &addr).await;
        first.expect("first resolve must succeed");

        // Second resolve on the same engine must hit the local cache.
        let (second, events) = resolve_collecting_events(&engine, &addr).await;
        second.expect("second resolve must succeed");

        // Exactly one: a hit returns from the first probe, so the second probe
        // never runs — and a warm target must not also count a miss.
        assert_eq!(
            count_kind(
                &events,
                |e| matches!(e, BuildEventKind::LocalCacheHit { addr } if addr == "//pkg:a")
            ),
            1,
            "warm resolve must emit exactly one LocalCacheHit, got {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.kind, BuildEventKind::LocalCacheMiss { .. })),
            "warm resolve must not emit LocalCacheMiss, got {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.kind, BuildEventKind::ExecuteStart { .. })),
            "warm resolve must not re-execute (no ExecuteStart), got {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.kind, BuildEventKind::ExecuteEnd { .. })),
            "warm resolve must not re-execute (no ExecuteEnd), got {events:?}"
        );
        Ok(())
    }

    /// Two requests racing one cold addr produce **one** miss and **one** hit
    /// between them — never a target counted as both.
    ///
    /// This is the other half of the double-count bug. Both requests probe under
    /// the read lock and both miss; one wins the write lock, executes and
    /// caches, and the loser's re-probe under that same lock hits. When the probe
    /// itself emitted the miss, the loser reported `Miss` *and* `Hit` for one
    /// target — inflating the miss count and letting `built + cached` exceed the
    /// target count. Only the winner's settled miss may be emitted.
    ///
    /// The winner is nondeterministic, but the totals across both streams are
    /// not: whatever the interleaving (including the degenerate sequential one),
    /// exactly one execute happens and exactly one of each event.
    #[tokio::test]
    async fn concurrent_cold_resolves_emit_one_miss_and_one_hit() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        // Separate `RequestState`s: the per-request memoizer dedups within a
        // request, so only distinct requests can reach the lock protocol at all.
        let (a, b) = tokio::join!(
            resolve_collecting_events(&engine, &addr),
            resolve_collecting_events(&engine, &addr),
        );
        a.0.expect("first concurrent resolve must succeed");
        b.0.expect("second concurrent resolve must succeed");

        let events: Vec<BuildEvent> = a.1.into_iter().chain(b.1).collect();
        let count = |pred: fn(&BuildEventKind) -> bool| count_kind(&events, pred);
        assert_eq!(
            count(|e| matches!(e, BuildEventKind::LocalCacheMiss { addr } if addr == "//pkg:a")),
            1,
            "expected exactly one LocalCacheMiss across both requests, got {events:?}"
        );
        assert_eq!(
            count(|e| matches!(e, BuildEventKind::LocalCacheHit { addr } if addr == "//pkg:a")),
            1,
            "the loser's re-probe is the only hit, got {events:?}"
        );
        assert_eq!(
            count(|e| matches!(e, BuildEventKind::ExecuteStart { addr, .. } if addr == "//pkg:a")),
            1,
            "the write lock must let exactly one request execute, got {events:?}"
        );

        // contended_late_hit_counts_once: the per-target outcome follows the same
        // rule — the winner's request reports one `Miss`, the loser's late re-probe
        // one `LocalHit`, and neither request reports the target twice.
        assert_eq!(
            count_outcome(&events, "//pkg:a", hcore::events::CacheOutcomeKind::Miss),
            1,
            "expected exactly one Miss outcome across both requests, got {events:?}"
        );
        assert_eq!(
            count_outcome(
                &events,
                "//pkg:a",
                hcore::events::CacheOutcomeKind::LocalHit
            ),
            1,
            "expected exactly one LocalHit outcome across both requests, got {events:?}"
        );
        assert_eq!(count_outcomes(&events), 2, "{events:?}");
        Ok(())
    }

    /// A `cache = False` target can never hit, so it must not show up in the
    /// hit/miss stats at all — every consumer (TUI, CI summary, GHA, telemetry)
    /// folds these events, and counting a target that *cannot* be cached as a
    /// "miss" misreports cache effectiveness on every run.
    #[tokio::test]
    async fn uncacheable_target_emits_no_cache_hit_or_miss_events() -> anyhow::Result<()> {
        let target = pluginstatictarget::Target {
            cache: Some(hcore::htvalue::Value::Bool(false)),
            ..static_target_run("//pkg:nocache", "true")
        };
        let (engine, _home) = engine_with_home(vec![target])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:nocache")?;

        // Resolve twice: neither the cold nor the repeat run may emit any
        // cache hit/miss event for an uncacheable target.
        for pass in ["cold", "repeat"] {
            let (res, events) = resolve_collecting_events(&engine, &addr).await;
            res.unwrap_or_else(|e| panic!("{pass} resolve must succeed: {e:#}"));
            assert!(
                !events.iter().any(|e| matches!(
                    &e.kind,
                    BuildEventKind::LocalCacheHit { .. }
                        | BuildEventKind::LocalCacheMiss { .. }
                        | BuildEventKind::RemoteCacheHit { .. }
                        | BuildEventKind::RemoteCacheMiss { .. }
                        | BuildEventKind::CacheOutcome { .. }
                        | BuildEventKind::CacheHitRebuilt { .. }
                )),
                "{pass}: uncacheable target must emit no cache events, got {events:?}"
            );
            // It executes every time, announced with `cache: false` so views can
            // tell an uncacheable execute from a cache-miss execute.
            assert!(
                events.iter().any(|e| matches!(
                    &e.kind,
                    BuildEventKind::ExecuteStart { addr, cache: false, .. } if addr == "//pkg:nocache"
                )),
                "{pass}: expected ExecuteStart{{cache:false}}, got {events:?}"
            );
        }

        // `--force` is the other way a resolution becomes uncacheable, and it
        // shares the same early return today. Pin it separately so splitting
        // that branch (e.g. teaching force to probe the cache in order to
        // invalidate it) cannot silently put forced targets back in the stats.
        let (forced_engine, _forced_home) =
            engine_with_home(vec![static_target_run("//pkg:forced", "true")])?;
        let forced_addr = hmodel::htaddr::parse_addr("//pkg:forced")?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = forced_engine.new_state_with_events(true, Some(tx));
        Arc::clone(&forced_engine)
            .result_addr(
                rs.clone(),
                &forced_addr,
                OutputMatcher::All,
                &ResultOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("forced resolve must succeed");
        drop(rs);
        let mut forced_events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            forced_events.push(ev);
        }
        assert!(
            !forced_events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::LocalCacheHit { .. }
                    | BuildEventKind::LocalCacheMiss { .. }
                    | BuildEventKind::RemoteCacheHit { .. }
                    | BuildEventKind::RemoteCacheMiss { .. }
                    | BuildEventKind::CacheOutcome { .. }
                    | BuildEventKind::CacheHitRebuilt { .. }
            )),
            "a forced resolve must emit no cache events, got {forced_events:?}"
        );
        Ok(())
    }

    // ─── Per-target cache outcome (`CacheOutcome` / `CacheHitRebuilt`) ───────

    /// Resolve `addr` with `outputs` and `opts` on a fresh event-collecting
    /// request; the general form of [`resolve_collecting_events`].
    async fn resolve_collecting_events_with(
        engine: &Arc<Engine>,
        addr: &Addr,
        outputs: OutputMatcher,
        opts: &ResultOptions,
    ) -> (anyhow::Result<Arc<EResult>>, Vec<BuildEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let res = engine
            .clone()
            .result_addr(rs.clone(), addr, outputs, opts)
            .await;
        drop(rs);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        (res, events)
    }

    /// How many `CacheOutcome { outcome }` events name `addr`.
    fn count_outcome(
        events: &[BuildEvent],
        addr: &str,
        outcome: hcore::events::CacheOutcomeKind,
    ) -> usize {
        count_kind(
            events,
            |e| matches!(e, BuildEventKind::CacheOutcome { addr: a, outcome: o, .. } if a == addr && *o == outcome),
        )
    }

    fn count_outcomes(events: &[BuildEvent]) -> usize {
        count_kind(events, |e| matches!(e, BuildEventKind::CacheOutcome { .. }))
    }

    fn count_rebuilt(events: &[BuildEvent], was: hcore::events::CacheHitKind) -> usize {
        count_kind(
            events,
            |e| matches!(e, BuildEventKind::CacheHitRebuilt { was: w, .. } if *w == was),
        )
    }

    /// Bash target with two output groups (`a`, `b`) and a slow, deterministic
    /// build — so two callers asking for different groups of one addr overlap
    /// in the rebuild, and the rebuild reproduces the recorded hashouts.
    fn slow_two_group_target(addr: &str) -> pluginstatictarget::Target {
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "bash".to_string(),
            run: Some("sleep 0.3; echo a > $OUT_A; echo b > $OUT_B".to_string()),
            out: HashMap::from([
                ("a".to_string(), vec!["a.txt".to_string()]),
                ("b".to_string(), vec!["b.txt".to_string()]),
            ]),
            ..Default::default()
        }
    }

    /// Resolve `addr` twice concurrently in ONE request, once per output group,
    /// and collect the request's events.
    async fn resolve_both_groups_concurrently(
        engine: &Arc<Engine>,
        addr: &Addr,
    ) -> Vec<BuildEvent> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let spawn_group = |group: &str| {
            let outputs = OutputMatcher::Exact(vec![group.to_string()]);
            tokio::spawn(enclose!((engine, rs, addr) async move {
                engine
                    .result_addr(rs, &addr, outputs, &ResultOptions::default())
                    .await
            }))
        };
        let (t1, t2) = (spawn_group("a"), spawn_group("b"));
        let (a, b) = tokio::time::timeout(Duration::from_secs(30), async {
            (t1.await.expect("join a"), t2.await.expect("join b"))
        })
        .await
        .expect("the two variants must not deadlock");
        a.expect("group a resolves (rebuilt)");
        b.expect("group b resolves (rebuilt)");
        drop(rs);
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        events
    }

    /// A hit whose blobs prove unreadable is taken back once per addr per
    /// request, however many output variants of it find the bytes gone — for
    /// both hit tiers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gone_blobs_rebuild_once() -> anyhow::Result<()> {
        use hcore::events::{CacheHitKind, CacheOutcomeKind};
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let targets = || vec![slow_two_group_target("//pkg:t")];

        // ── was: Remote — the remote advertises blobs it cannot serve.
        {
            let remote = tempdir()?;
            let remote_uri = format!("file://{}", remote.path().display());
            let (seeder, _seeder_home) = engine_with_remote_bash(targets(), &remote_uri)?;
            let seed_rs = seeder.new_state();
            resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
            drain_bg(seed_rs).await;

            let (engine, _home) = engine_with_remote_bash(targets(), &remote_uri)?;
            let mut engine = engine;
            let home = engine.home.to_path_buf();
            Arc::get_mut(&mut engine)
                .expect("engine must not be shared yet")
                .remote_caches = crate::engine::RemoteCacheSet::backend_slot(
                Arc::new(EvictedBlobBackend {
                    root: remote.path().to_path_buf(),
                }),
                home,
            );

            let events = resolve_both_groups_concurrently(&engine, &addr).await;
            assert_eq!(
                count_outcome(&events, "//pkg:t", CacheOutcomeKind::RemoteHit),
                1,
                "was Remote: one RemoteHit outcome: {events:?}"
            );
            assert_eq!(count_outcomes(&events), 1, "was Remote: {events:?}");
            assert_eq!(
                count_rebuilt(&events, CacheHitKind::Remote),
                1,
                "was Remote: exactly one CacheHitRebuilt across both variants: {events:?}"
            );
            assert_eq!(count_rebuilt(&events, CacheHitKind::Local), 0);
        }

        // ── was: Local — a locally-mirrored manifest whose blobs were never
        // downloaded, and are then evicted from the remote too.
        {
            let remote = tempdir()?;
            let remote_uri = format!("file://{}", remote.path().display());
            let (seeder, _seeder_home) = engine_with_remote_bash(targets(), &remote_uri)?;
            let seed_rs = seeder.new_state();
            resolve(&seeder, &seed_rs, &addr, OutputMatcher::All).await?;
            drain_bg(seed_rs).await;

            let (engine, _home) = engine_with_remote_bash(targets(), &remote_uri)?;
            // Hashout only: mirrors the manifest locally, pulls no blob.
            let rs1 = engine.new_state();
            let folded = resolve(&engine, &rs1, &addr, OutputMatcher::None).await?;
            drain_bg(rs1).await;
            drop(folded);

            assert!(evict_remote_blobs(remote.path()) > 0);

            let events = resolve_both_groups_concurrently(&engine, &addr).await;
            assert_eq!(
                count_outcome(&events, "//pkg:t", CacheOutcomeKind::LocalHit),
                1,
                "was Local: one LocalHit outcome: {events:?}"
            );
            assert_eq!(count_outcomes(&events), 1, "was Local: {events:?}");
            assert_eq!(
                count_rebuilt(&events, CacheHitKind::Local),
                1,
                "was Local: exactly one CacheHitRebuilt across both variants: {events:?}"
            );
            assert_eq!(count_rebuilt(&events, CacheHitKind::Remote), 0);
        }
        Ok(())
    }

    /// A target that opts out of the remote is still a cacheable target: it
    /// misses once, and no remote lookup is reported for it.
    #[tokio::test]
    async fn remote_disabled_target_misses_once() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let (engine, _home) = engine_with_remote(vec![no_remote_target("//pkg:t")], &remote_uri)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("remote-disabled target resolves");
        assert_eq!(
            count_outcome(&events, "//pkg:t", hcore::events::CacheOutcomeKind::Miss),
            1,
            "{events:?}"
        );
        assert_eq!(count_outcomes(&events), 1, "{events:?}");
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::RemoteCacheMiss { .. }
            )),
            0,
            "the remote was never consulted: {events:?}"
        );
        Ok(())
    }

    /// The outcome is settled before the build: a build that then fails still
    /// had to build, and counts as exactly one miss.
    #[tokio::test]
    async fn failed_build_is_one_miss() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "false")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        assert!(res.is_err(), "run:false target must fail");
        assert_eq!(
            count_outcome(&events, "//pkg:a", hcore::events::CacheOutcomeKind::Miss),
            1,
            "{events:?}"
        );
        assert_eq!(count_outcomes(&events), 1, "{events:?}");
        Ok(())
    }

    /// `--force` skips the cache, so a forced run of a warm, cacheable target
    /// has no outcome — not a hit (it executed), not a miss (it never looked).
    #[tokio::test]
    async fn forced_run_emits_no_outcome() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (warm, _) = resolve_collecting_events(&engine, &addr).await;
        warm.expect("warming resolve");

        let (res, events) = resolve_collecting_events_with(
            &engine,
            &addr,
            OutputMatcher::All,
            &ResultOptions {
                force: true,
                ..Default::default()
            },
        )
        .await;
        res.expect("forced resolve");
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.kind, BuildEventKind::ExecuteStart { .. })),
            "a forced run executes: {events:?}"
        );
        assert_eq!(count_outcomes(&events), 0, "{events:?}");
        assert_eq!(
            count_kind(&events, |e| matches!(
                e,
                BuildEventKind::CacheHitRebuilt { .. }
            )),
            0,
            "{events:?}"
        );
        Ok(())
    }

    /// Remote store whose every read errors — a remote that is down.
    struct ErroringRemoteBackend;

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for ErroringRemoteBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            anyhow::bail!("remote down: read {key}")
        }
        async fn open_write(
            &self,
            key: &str,
        ) -> anyhow::Result<Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            anyhow::bail!("remote down: write {key}")
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            anyhow::bail!("remote down: exists {key}")
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("remote down: list {prefix}")
        }
    }

    /// A remote whose manifest lookup errors does not fail the resolution:
    /// `fetch_manifest` records the error against the cache's breaker and
    /// answers "absent", so the target is an ordinary miss — one `Miss`
    /// outcome, never a hit and never two outcomes.
    #[tokio::test]
    async fn remote_probe_error_is_one_miss() -> anyhow::Result<()> {
        let remote = tempdir()?;
        let remote_uri = format!("file://{}", remote.path().display());
        let (engine, _home) =
            engine_with_remote(vec![static_target_run("//pkg:a", "true")], &remote_uri)?;
        let mut engine = engine;
        let home = engine.home.to_path_buf();
        Arc::get_mut(&mut engine)
            .expect("engine must not be shared yet")
            .remote_caches =
            crate::engine::RemoteCacheSet::backend_slot(Arc::new(ErroringRemoteBackend), home);
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("a remote read error is absence, not a failure");
        assert_eq!(
            count_outcome(&events, "//pkg:a", hcore::events::CacheOutcomeKind::Miss),
            1,
            "{events:?}"
        );
        assert_eq!(count_outcomes(&events), 1, "{events:?}");
        Ok(())
    }

    /// The outcome is per request: two sequential requests over a warm cache
    /// each report their own hit.
    #[tokio::test]
    async fn two_requests_each_count() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let (warm, _) = resolve_collecting_events(&engine, &addr).await;
        warm.expect("warming resolve");

        for pass in ["first", "second"] {
            let (res, events) = resolve_collecting_events(&engine, &addr).await;
            res.unwrap_or_else(|e| panic!("{pass} warm resolve: {e:#}"));
            assert_eq!(
                count_outcome(
                    &events,
                    "//pkg:a",
                    hcore::events::CacheOutcomeKind::LocalHit
                ),
                1,
                "{pass}: {events:?}"
            );
            assert_eq!(count_outcomes(&events), 1, "{pass}: {events:?}");
        }
        Ok(())
    }

    /// The rebuild guard hands the hit tier back exactly once, and never on a
    /// cell that did not hit.
    #[test]
    fn take_rebuilt_swaps_once() {
        let cell = |hit| LockedResolution {
            guard: None,
            executed: None,
            manifest: None,
            manifest_meta: None,
            remote: RemoteCell::new(),
            hit,
            rebuilt: Default::default(),
        };
        let local = cell(Some(hcore::events::CacheHitKind::Local));
        assert_eq!(
            local.take_rebuilt(),
            Some(hcore::events::CacheHitKind::Local)
        );
        assert_eq!(local.take_rebuilt(), None);
        assert_eq!(local.take_rebuilt(), None);

        let executed = cell(None);
        assert_eq!(executed.take_rebuilt(), None);
        assert_eq!(executed.take_rebuilt(), None);
    }

    #[tokio::test]
    async fn failing_target_carries_error_in_execute_and_result_end() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "false")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (res, events) = resolve_collecting_events(&engine, &addr).await;
        assert!(res.is_err(), "run:false target must fail");

        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::ExecuteEnd { addr, error: Some(_) } if addr == "//pkg:a"
            )),
            "ExecuteEnd must carry the error (drop-guard on ? path), got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::ResultEnd { addr: a, error: Some(_), .. } if *a == addr
            )),
            "ResultEnd must carry the error, got {events:?}"
        );
        for e in &events {
            assert!(e.at_unix_ms > 0, "event missing at_unix_ms stamp: {e:?}");
        }
        Ok(())
    }

    /// `execute` decides once whether a failed run is a stop, before filling
    /// its failure slot. A cancel landing after that decision — fail-fast
    /// reaping another root while this one's slot fills — leaves it a
    /// failure: `ResultEnd` says so, the request does not remember it as a
    /// stop, and its failure is recorded. The hook cancels the request
    /// synchronously on the failed `ExecuteEnd`, which is dispatched after
    /// the decision and before `ResultEnd`: the race, every time.
    #[tokio::test]
    async fn a_failure_execute_kept_stays_one_when_the_request_is_cancelled_after()
    -> anyhow::Result<()> {
        use crate::engine::hook::Hook;
        use hcore::hasync::StdCancellationToken;

        /// Cancels the token it holds on `//pkg:a`'s failed `ExecuteEnd`.
        #[derive(Default)]
        struct CancelOnExecuteEnd(std::sync::OnceLock<StdCancellationToken>);
        impl Hook for CancelOnExecuteEnd {
            fn name(&self) -> String {
                "cancel-on-execute-end".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                if let BuildEventKind::ExecuteEnd {
                    addr,
                    error: Some(_),
                } = &ev.kind
                    && addr == "//pkg:a"
                    && let Some(token) = self.0.get()
                {
                    token.cancel();
                }
            }
            fn on_close(&self) {}
        }

        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        let provider =
            pluginstatictarget::Provider::new(vec![static_target_run("//pkg:a", "exit 1")])?;
        engine.register_provider(move |_| Box::new(provider))?;
        let hook = Arc::new(CancelOnExecuteEnd::default());
        engine.register_hook(Arc::clone(&hook) as Arc<dyn Hook>)?;
        let engine = Arc::new(engine);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        assert!(hook.0.set(rs.ctoken().clone()).is_ok(), "token set once");
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let res = Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        assert!(res.is_err(), "exit 1 fails");
        assert!(rs.ctoken().is_cancelled(), "the hook cancelled the request");

        let mut ends = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let BuildEventKind::ResultEnd {
                addr: a, cancelled, ..
            } = ev.kind
                && a == addr
            {
                ends.push(cancelled);
            }
        }
        assert_eq!(ends, vec![false], "one ResultEnd, and it is a failure");
        assert!(!rs.was_cancelled("//pkg:a"), "not remembered as a stop");
        assert_eq!(
            rs.take_failures()
                .iter()
                .map(|f| f.addr.format())
                .collect::<Vec<_>>(),
            vec!["//pkg:a".to_owned()],
            "the failure is recorded"
        );
        Ok(())
    }

    #[tokio::test]
    async fn result_emits_matched_with_resolved_set() -> anyhow::Result<()> {
        let (engine, _home) = engine_with_home(vec![
            static_target_run("//pkg:a", "true"),
            static_target_run("//pkg:b", "true"),
        ])?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let batch = engine
            .clone()
            .result(
                rs.clone(),
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        assert_eq!(batch.ok.len(), 2);
        drop(rs);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }

        // The matched set streams incrementally (one event per match) and is
        // followed by a final `complete` marker.
        let mut matched: Vec<String> = Vec::new();
        let mut saw_complete = false;
        for e in &events {
            if let BuildEventKind::Matched { addrs, complete } = &e.kind {
                matched.extend(addrs.iter().cloned());
                saw_complete |= *complete;
            }
        }
        assert!(
            saw_complete,
            "result must emit a final complete Matched event"
        );
        assert_eq!(matched.len(), 2, "matched set: {matched:?}");
        assert!(matched.contains(&"//pkg:a".to_string()), "{matched:?}");
        assert!(matched.contains(&"//pkg:b".to_string()), "{matched:?}");
        Ok(())
    }

    #[tokio::test]
    async fn result_emits_provisional_zero_matched_up_front() -> anyhow::Result<()> {
        // The matched line is advertised the instant the query starts: the first
        // Matched event carries an empty set with complete=false (provisional
        // "~0"), before any match has streamed.
        let (engine, _home) = engine_with_home(vec![
            static_target_run("//pkg:a", "true"),
            static_target_run("//pkg:b", "true"),
        ])?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        engine
            .clone()
            .result(
                rs.clone(),
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drop(rs);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let first = events
            .iter()
            .find_map(|e| match &e.kind {
                BuildEventKind::Matched { addrs, complete } => Some((addrs.clone(), *complete)),
                _ => None,
            })
            .expect("a Matched event must be emitted");
        assert_eq!(
            first,
            (Vec::new(), false),
            "first Matched event must advertise an empty, provisional set"
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_addr_result_addr_emits_matched_complete() -> anyhow::Result<()> {
        // The single-addr entry (run of one addr) goes straight to
        // `result_addr`, which must announce the set-of-one as complete.
        let (engine, _home) = engine_with_home(vec![static_target_run("//pkg:a", "true")])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drop(rs);

        let mut matched: Vec<String> = Vec::new();
        let mut saw_complete = false;
        while let Ok(ev) = rx.try_recv() {
            if let BuildEventKind::Matched { addrs, complete } = &ev.kind {
                matched.extend(addrs.iter().cloned());
                saw_complete |= *complete;
            }
        }
        assert!(saw_complete, "single-addr must emit complete Matched");
        assert_eq!(matched, vec!["//pkg:a".to_string()], "matched: {matched:?}");
        Ok(())
    }

    #[tokio::test]
    async fn inner_result_does_not_re_emit_matched() -> anyhow::Result<()> {
        // Only the first/top-level `result` owns the matched stream. A second
        // `result` sharing the same request data (the "inner" case) must stay
        // silent so it can't inflate the matched count or trip `complete`.
        let (engine, _home) = engine_with_home(vec![
            static_target_run("//pkg:a", "true"),
            static_target_run("//pkg:b", "true"),
        ])?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));

        // First call claims the stream and emits Matched.
        engine
            .clone()
            .result(
                rs.clone(),
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;

        // Drain everything the first call emitted.
        while rx.try_recv().is_ok() {}

        // Second call on the same request data must not emit any Matched event.
        engine
            .clone()
            .result(
                rs.clone(),
                &Matcher::Package(PkgBuf::from("pkg")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        drop(rs);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.kind, BuildEventKind::Matched { .. })),
            "inner result must not emit Matched, got {events:?}"
        );
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Per-addr result-lock self-deadlock regression (mem_locked_result).
    // ----------------------------------------------------------------------

    use crate::engine::driver::targetdef::{CacheConfig, Output};
    use crate::engine::driver::{
        ApplyTransitiveResponse, ConfigRequest as DriverConfigRequest,
        ConfigResponse as DriverConfigResponse, Driver as RawDriver, ParseResponse, RunRequest,
        RunResponse,
    };
    use async_trait::async_trait;

    /// Raw driver whose `run` produces one cacheable Raw output per `(group,
    /// name)` in `outputs` and counts executions. Lets the per-addr result-lock
    /// paths be exercised without spawning a subprocess or writing real files.
    struct BlockingDriver {
        exec_count: SArc<AtomicUsize>,
        /// `(output group, artifact name)` pairs this target emits.
        outputs: SArc<Vec<(String, String)>>,
        /// When set, `run` hands `execute_cache` a sandbox-cleanup job (the way a
        /// real sandboxing bridge does) whose body records the name of the thread
        /// it ran on. That name is the only direct evidence of which background
        /// lane the rmdir was routed to.
        cleanup_thread: Option<SArc<std::sync::OnceLock<String>>>,
        /// When set, every output is this file as a borrowed `TarPath` instead
        /// of a raw `hi` — the shape whose storage the content scan decides.
        container: Option<SArc<std::path::PathBuf>>,
        /// When set, `run` notifies it, waits for its token and returns a bare
        /// `"cancelled"`, as exec does when the cancel lands after its spawn.
        bare_cancel: Option<SArc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl RawDriver for BlockingDriver {
        fn config(&self, _req: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
            Ok(DriverConfigResponse {
                name: "blocking".to_string(),
            })
        }
        fn schema(&self) -> crate::engine::driver::DriverSchema {
            crate::engine::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            req: ParseRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            Ok(ParseResponse {
                target_def: TargetDef {
                    addr: req.target_spec.addr.clone(),
                    outputs: self
                        .outputs
                        .iter()
                        .map(|(group, _)| Output {
                            group: group.clone(),
                            paths: vec![],
                        })
                        .collect(),
                    cache: CacheConfig::on(false),
                    hash: vec![1, 2, 3, 4],
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _req: RunRequest<'a, 'io>,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            self.exec_count.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.bare_cancel {
                started.notify_one();
                ctoken.cancelled().await;
                anyhow::bail!("cancelled");
            }
            Ok(RunResponse {
                artifacts: self
                    .outputs
                    .iter()
                    .map(|(group, name)| outputartifact::OutputArtifact {
                        group: group.clone(),
                        name: name.clone(),
                        r#type: outputartifact::Type::Output,
                        content: match &self.container {
                            Some(path) => outputartifact::Content::TarPath(
                                outputartifact::ContentPath::borrowed(
                                    path.to_string_lossy().into_owned(),
                                ),
                            ),
                            None => outputartifact::Content::Raw(outputartifact::ContentRaw {
                                data: b"hi".to_vec(),
                                path: name.clone(),
                                x: false,
                            }),
                        },
                        hashout: "feedface".to_string(),
                    })
                    .collect(),
                sandbox_cleanup: self.cleanup_thread.clone().map(|cell| {
                    Box::new(move || {
                        let name = std::thread::current()
                            .name()
                            .unwrap_or("<unnamed>")
                            .to_string();
                        drop(cell.set(name));
                        Ok(())
                    }) as crate::engine::driver::SandboxCleanupJob
                }),
                ..Default::default()
            })
        }
        async fn run_shell<'a, 'io>(
            &self,
            _req: RunRequest<'a, 'io>,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            anyhow::bail!("run_shell not supported by BlockingDriver")
        }
    }

    /// Provider serving exactly one `TargetSpec` (driven by `blocking`).
    struct OneTargetProvider {
        spec: TargetSpec,
    }

    impl crate::engine::provider::Provider for OneTargetProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "onetarget".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let spec = self.spec.clone();
            Box::pin(async move {
                if req.addr == spec.addr {
                    Ok(GetResponse::new(spec))
                } else {
                    Err(GetError::NotFound)
                }
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    /// [`OneTargetProvider`] whose `get` also answers `meta`.
    struct MetaTargetProvider {
        inner: OneTargetProvider,
        meta: Option<SArc<hplugin::provider::TargetMeta>>,
    }

    impl crate::engine::provider::Provider for MetaTargetProvider {
        fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            self.inner.config(req)
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            self.inner.list(req, ctoken)
        }
        fn list_packages<'a>(
            &'a self,
            req: ListPackagesRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            self.inner.list_packages(req, ctoken)
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let meta = self.meta.clone();
            let inner = self.inner.get(req, ctoken);
            Box::pin(async move {
                let mut res = inner.await?;
                res.meta = meta;
                Ok(res)
            })
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            self.inner.probe(req, ctoken)
        }
    }

    async fn spec_meta_of(
        meta: Option<SArc<hplugin::provider::TargetMeta>>,
    ) -> anyhow::Result<Option<SArc<hplugin::provider::TargetMeta>>> {
        let dir = tempdir()?;
        let mut engine = Engine::new(Config::for_tests(dir.path()))?;
        let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "blocking".to_string(),
            ..Default::default()
        };
        engine.register_provider(move |_| {
            Box::new(MetaTargetProvider {
                inner: OneTargetProvider { spec },
                meta,
            })
        })?;
        let engine = Arc::new(engine);
        let spec = engine.clone().get_spec(engine.new_state(), &addr).await?;
        Ok(spec.meta.clone())
    }

    /// The engine memoizes the provider's own `Arc` beside the spec, and a
    /// target with no meta stays a bare `None`: nothing is allocated for it.
    #[tokio::test]
    async fn get_without_meta_allocates_nothing() -> anyhow::Result<()> {
        assert!(spec_meta_of(None).await?.is_none());

        let decl = hplugin::provider::MetaDecl {
            doc: Some("Run it".to_string()),
            ..Default::default()
        };
        let meta = SArc::new(
            hplugin::provider::TargetMeta::check(&decl)?
                .meta
                .context("a doc is meta")?,
        );
        let got = spec_meta_of(Some(SArc::clone(&meta)))
            .await?
            .context("meta dropped on the way to the engine spec")?;
        assert!(SArc::ptr_eq(&got, &meta), "the provider's Arc, not a copy");
        Ok(())
    }

    /// Engine with the `blocking` driver + a single cacheable target `//pkg:a`.
    /// Holds the cache/lock dirs in the returned `TempDir` (kept alive by caller).
    fn blocking_engine(
        exec_count: SArc<AtomicUsize>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir, Addr)> {
        blocking_engine_outputs(exec_count, vec![("main".to_string(), "out".to_string())])
    }

    /// Like [`blocking_engine`] but with a custom set of `(group, name)` outputs,
    /// for exercising multi-output / partial-cache behavior.
    fn blocking_engine_outputs(
        exec_count: SArc<AtomicUsize>,
        outputs: Vec<(String, String)>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir, Addr)> {
        blocking_engine_full(exec_count, outputs, "a", None, None)
    }

    /// Full form.
    ///
    /// `target_name` names the single target under `//pkg`. `cleanup_thread`
    /// makes the driver hand back a sandbox-cleanup job that records the thread
    /// it ran on. `wrap_cache` wraps the engine's `LocalCache`, which is how a
    /// test observes the thread the post-write trim ran on.
    /// Decorates the engine's `LocalCache` — how a test observes the thread the
    /// post-write trim ran on.
    type CacheWrapper<'a> = &'a dyn Fn(
        SArc<dyn crate::engine::local_cache::LocalCache>,
    ) -> SArc<dyn crate::engine::local_cache::LocalCache>;

    fn blocking_engine_full(
        exec_count: SArc<AtomicUsize>,
        outputs: Vec<(String, String)>,
        target_name: &str,
        cleanup_thread: Option<SArc<std::sync::OnceLock<String>>>,
        wrap_cache: Option<CacheWrapper<'_>>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir, Addr)> {
        let dir = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            // sqlite-direct (no in-memory layer) so `list_target_entries` /
            // `delete` reflect writes synchronously — the partial-cache test
            // discovers the hashin and drops a blob by name deterministically.
            mem_cache: crate::engine::MemCacheOptions {
                capacity_bytes: 0,
                ..Default::default()
            },
            ..Config::for_tests(dir.path())
        })?;
        if let Some(wrap) = wrap_cache {
            engine.local_cache = wrap(engine.local_cache.clone());
        }
        engine.register_driver(|_| {
            Box::new(BlockingDriver {
                exec_count,
                outputs: SArc::new(outputs),
                cleanup_thread,
                container: None,
                bare_cancel: None,
            })
        })?;
        let addr = Addr::new(
            PkgBuf::from("pkg"),
            target_name.to_string(),
            Default::default(),
        );
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "blocking".to_string(),
            ..Default::default()
        };
        engine.register_provider(move |_| Box::new(OneTargetProvider { spec }))?;
        Ok((Arc::new(engine), dir, addr))
    }

    /// A Ctrl-C that lands while the driver runs is a cancellation, even when
    /// the driver reports it as an error of its own (exec's bare
    /// "cancelled"): typed, so the CLI reports an abort, and not recorded as
    /// the target's failure. Before, only a cancel that landed before the
    /// spawn came back typed, and `run_json_entries_cancelled` lost the race
    /// on CI.
    #[tokio::test]
    async fn a_cancel_during_the_run_is_a_cancellation_whatever_the_driver_says()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        let started = SArc::new(tokio::sync::Notify::new());
        engine.register_driver(enclose!((started) move |_| {
            Box::new(BlockingDriver {
                exec_count: SArc::new(AtomicUsize::new(0)),
                outputs: SArc::new(vec![("main".to_string(), "out".to_string())]),
                cleanup_thread: None,
                container: None,
                bare_cancel: Some(started),
            })
        }))?;
        let addr = Addr::new(PkgBuf::from("pkg"), "a".to_string(), Default::default());
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "blocking".to_string(),
            ..Default::default()
        };
        engine.register_provider(move |_| Box::new(OneTargetProvider { spec }))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let run = tokio::spawn(enclose!((engine, rs, addr) async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(drop)
        }));
        tokio::time::timeout(Duration::from_secs(30), started.notified())
            .await
            .expect("the driver runs");
        rs.ctoken().cancel();
        let err = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("the cancelled run ends")
            .expect("run task")
            .expect_err("cancelled");
        assert!(
            downcast_chain_ref::<CancelledError>(&err).is_some(),
            "expected a cancellation, got: {err:#}"
        );
        assert!(
            rs.get_failure(&addr).is_none(),
            "a cancellation is not the target's failure"
        );
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Declared host paths: the write check (I6, I8) and the stale miss (I4, I5).
    // ----------------------------------------------------------------------

    /// Raw driver whose run declares `paths` as host paths. They are kept raw
    /// and turned into `HostPath`s inside `run`, so a path of the wrong shape
    /// fails the run the way it fails a real driver's.
    struct HostPathDriver {
        exec_count: SArc<AtomicUsize>,
        paths: Vec<std::path::PathBuf>,
        cache: CacheConfig,
        /// Each run's output is `out-<n>`, `n` the run's index, instead of a
        /// constant: a re-run's `hashout` differs from the entry it replaces.
        vary_hashout: bool,
        /// `run` creates every declared path before declaring it, the way a
        /// rebuild brings a collected store path back.
        create: bool,
        /// Every run after the first also returns a second artifact whose
        /// container does not exist: the cache write commits `out`'s blob,
        /// then fails before the manifest.
        broken_rerun: bool,
    }

    impl HostPathDriver {
        fn new(exec_count: SArc<AtomicUsize>, paths: Vec<std::path::PathBuf>) -> Self {
            Self {
                exec_count,
                paths,
                cache: CacheConfig::on(false),
                vary_hashout: false,
                create: false,
                broken_rerun: false,
            }
        }
    }

    #[async_trait]
    impl RawDriver for HostPathDriver {
        fn config(&self, _req: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
            Ok(DriverConfigResponse {
                name: "hostpaths".to_string(),
            })
        }
        fn schema(&self) -> crate::engine::driver::DriverSchema {
            crate::engine::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            req: ParseRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            Ok(ParseResponse {
                target_def: TargetDef {
                    addr: req.target_spec.addr.clone(),
                    outputs: vec![Output {
                        group: "main".to_string(),
                        paths: vec![],
                    }],
                    cache: self.cache,
                    hash: vec![1, 2, 3, 4],
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _req: RunRequest<'a, 'io>,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            let n = self.exec_count.fetch_add(1, Ordering::SeqCst);
            if self.create {
                for p in &self.paths {
                    std::fs::write(p, b"").with_context(|| format!("creating {}", p.display()))?;
                }
            }
            let host_paths = self
                .paths
                .iter()
                .map(|p| hplugin::driver::HostPath::from_path(p))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let hashout = if self.vary_hashout {
                format!("out-{n}")
            } else {
                "feedface".to_string()
            };
            let mut artifacts = vec![outputartifact::OutputArtifact {
                group: "main".to_string(),
                name: "out".to_string(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                    data: hashout.as_bytes().to_vec(),
                    path: "out".to_string(),
                    x: false,
                }),
                hashout,
            }];
            if self.broken_rerun && n > 0 {
                artifacts.push(outputartifact::OutputArtifact {
                    group: "main".to_string(),
                    name: "broken".to_string(),
                    r#type: outputartifact::Type::Output,
                    content: outputartifact::Content::TarPath(
                        outputartifact::ContentPath::borrowed("/nonexistent/heph-test/broken.tar"),
                    ),
                    hashout: "broken".to_string(),
                });
            }
            Ok(RunResponse {
                host_paths,
                artifacts,
                ..Default::default()
            })
        }
        async fn run_shell<'a, 'io>(
            &self,
            _req: RunRequest<'a, 'io>,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            anyhow::bail!("run_shell not supported by HostPathDriver")
        }
    }

    /// Engine whose single target `//pkg:a` is driven by `driver`, over a
    /// sqlite-direct cache so a test reads back exactly what was written.
    fn host_path_engine(
        driver: HostPathDriver,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir, Addr)> {
        let dir = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            mem_cache: crate::engine::MemCacheOptions {
                capacity_bytes: 0,
                ..Default::default()
            },
            ..Config::for_tests(dir.path())
        })?;
        engine.register_driver(move |_| Box::new(driver))?;
        let addr = Addr::new(PkgBuf::from("pkg"), "a".to_string(), Default::default());
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "hostpaths".to_string(),
            ..Default::default()
        };
        engine.register_provider(move |_| Box::new(OneTargetProvider { spec }))?;
        Ok((Arc::new(engine), dir, addr))
    }

    /// One request for `addr`, its result dropped at once.
    async fn run_host_path_target(
        engine: &Arc<Engine>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        engine
            .clone()
            .result_addr(rs, addr, OutputMatcher::All, &ResultOptions::default())
            .await
            .map(drop)
    }

    /// Every manifest the cache holds for `addr`.
    fn manifests_of(engine: &Engine, addr: &Addr) -> anyhow::Result<Vec<Manifest>> {
        let mut out = Vec::new();
        for hashin in engine.local_cache.list_target_entries(addr)? {
            if let Some(m) = Engine::read_manifest_from(&engine.local_cache, addr, &hashin)? {
                out.push(m);
            }
        }
        Ok(out)
    }

    fn path_str(p: &std::path::Path) -> String {
        p.to_str().expect("utf-8 tempdir").to_owned()
    }

    /// I8's adversarial table, and I6: every refused list fails the run and
    /// leaves no manifest; every accepted one is stored deduplicated, sorted
    /// and normalized.
    #[tokio::test]
    async fn host_paths_refused() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::PathBuf;

        let dir = tempdir()?;
        let existing = |name: &str| -> anyhow::Result<PathBuf> {
            let p = dir.path().join(name);
            std::fs::write(&p, b"")?;
            Ok(p)
        };
        let many = |k: usize| -> anyhow::Result<Vec<PathBuf>> {
            (0..k).map(|i| existing(&format!("p{i}"))).collect()
        };
        let f = existing("f")?;
        let root = path_str(dir.path());

        // (case, paths, remote on, what the error says)
        let refused: Vec<(&str, Vec<PathBuf>, bool, String)> = vec![
            (
                "relative",
                vec![PathBuf::from("nix/store/x")],
                false,
                "is not absolute".into(),
            ),
            (
                "dot-dot",
                vec![PathBuf::from(format!("{root}/x/../f"))],
                false,
                "is not normalized".into(),
            ),
            ("empty", vec![PathBuf::new()], false, "is empty".into()),
            (
                "NUL byte",
                vec![PathBuf::from(format!("{root}/f\0g"))],
                false,
                "contains a NUL byte".into(),
            ),
            (
                "non-UTF-8",
                vec![PathBuf::from(std::ffi::OsStr::from_bytes(
                    &[root.as_bytes(), b"/\xff"].concat(),
                ))],
                false,
                "is not UTF-8".into(),
            ),
            (
                "missing at write",
                vec![f.clone(), dir.path().join("missing")],
                false,
                format!(
                    "declares host path {}, which does not exist",
                    path_str(&dir.path().join("missing"))
                ),
            ),
            (
                // ENAMETOOLONG on Linux and macOS (NAME_MAX 255): not "does not exist".
                "unstattable at write",
                vec![dir.path().join("n".repeat(300))],
                false,
                format!(
                    "declares host path {}, which cannot be checked",
                    path_str(&dir.path().join("n".repeat(300)))
                ),
            ),
            (
                "65 paths",
                many(65)?,
                false,
                "65 host paths declared, at most 64".into(),
            ),
            (
                "remote on",
                vec![f.clone()],
                true,
                format!(
                    "declares host paths ({}) with `cache.remote` on",
                    path_str(&f)
                ),
            ),
        ];
        for (case, paths, remote, says) in refused {
            let count = SArc::new(AtomicUsize::new(0));
            let mut driver = HostPathDriver::new(count.clone(), paths);
            driver.cache = CacheConfig::on(remote);
            let (engine, _home, addr) = host_path_engine(driver)?;
            let err = run_host_path_target(&engine, engine.new_state(), &addr)
                .await
                .expect_err(case);
            let msg = format!("{err:#}");
            assert!(msg.contains(&addr.format()), "{case}: {msg}");
            assert!(msg.contains(&says), "{case}: expected {says:?} in {msg}");
            assert_eq!(count.load(Ordering::SeqCst), 1, "{case}: ran once");
            assert!(
                engine.local_cache.list_target_entries(&addr)?.is_empty(),
                "{case}: a refused list leaves no entry"
            );
        }

        let sixty_four = many(64)?;
        let mut sixty_four_strs: Vec<String> = sixty_four.iter().map(|p| path_str(p)).collect();
        sixty_four_strs.sort();
        let mut with_dup = sixty_four.clone();
        with_dup.push(sixty_four[0].clone());

        // (case, paths, the list the manifest stores)
        let accepted: Vec<(&str, Vec<PathBuf>, Vec<String>)> = vec![
            (
                "trailing slash",
                vec![PathBuf::from(format!("{}/", path_str(&f)))],
                vec![path_str(&f)],
            ),
            ("exactly 64", sixty_four, sixty_four_strs.clone()),
            ("65 with one duplicate", with_dup, sixty_four_strs),
            (
                "the same path twice",
                vec![f.clone(), f.clone()],
                vec![path_str(&f)],
            ),
        ];
        for (case, paths, stored) in accepted {
            let count = SArc::new(AtomicUsize::new(0));
            let (engine, _home, addr) =
                host_path_engine(HostPathDriver::new(count.clone(), paths))?;
            run_host_path_target(&engine, engine.new_state(), &addr)
                .await
                .with_context(|| case.to_string())?;
            let manifests = manifests_of(&engine, &addr)?;
            assert_eq!(manifests.len(), 1, "{case}: one entry");
            assert_eq!(manifests[0].host_paths, stored, "{case}");
            // And the entry is live: a second request hits.
            run_host_path_target(&engine, engine.new_state(), &addr).await?;
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "{case}: the second run hit"
            );
        }
        Ok(())
    }

    /// I4: a declared path the engine cannot stat (`EACCES`, here a parent
    /// directory with no permissions) fails the target on a warm run rather
    /// than calling the entry stale and rebuilding it on every run.
    #[tokio::test]
    async fn host_path_stat_error_fails() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: `geteuid` takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping host_path_stat_error_fails: root ignores permissions");
            return Ok(());
        }

        /// Gives the locked directory its permissions back before the
        /// `TempDir` holding it is removed, even when an assertion fails.
        struct Unlock(std::path::PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                drop(std::fs::set_permissions(
                    &self.0,
                    std::fs::Permissions::from_mode(0o755),
                ));
            }
        }

        let dir = tempdir()?;
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked)?;
        let path = locked.join("x");
        std::fs::write(&path, b"")?;

        let count = SArc::new(AtomicUsize::new(0));
        let (engine, _home, addr) =
            host_path_engine(HostPathDriver::new(count.clone(), vec![path.clone()]))?;
        run_host_path_target(&engine, engine.new_state(), &addr).await?;

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
        let _unlock = Unlock(locked.clone());
        let err = run_host_path_target(&engine, engine.new_state(), &addr)
            .await
            .expect_err("a stat error fails the target");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("checking host path {}", path_str(&path))),
            "{msg}"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "a stat error is not a stale miss: nothing re-runs"
        );
        Ok(())
    }

    /// Run `fut` with a thread-local subscriber at `info` capturing into the
    /// returned string. A `#[tokio::test]` runtime is current-thread, so every
    /// engine task is polled, and logs, on this thread.
    async fn capture_info_logs<F: std::future::Future>(fut: F) -> (F::Output, String) {
        capture_logs(tracing_subscriber::filter::LevelFilter::INFO, fut).await
    }

    /// [`capture_info_logs`], at `level`.
    async fn capture_logs<F: std::future::Future>(
        level: tracing_subscriber::filter::LevelFilter,
        fut: F,
    ) -> (F::Output, String) {
        #[derive(Clone, Default)]
        struct Captured(SArc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .map_err(|e| std::io::Error::other(e.to_string()))?
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let log = Captured::default();
        let writer = log.clone();
        let out = {
            // A second live dispatcher keeps tracing from caching a callsite's
            // interest from whichever dispatcher saw it first, as in
            // `crates/e2e`'s `capture_logs`.
            let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
            let _guard = hcore::blocking::set_default(
                &tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .with_max_level(level)
                    .finish()
                    .into(),
            );
            fut.await
        };
        let text = String::from_utf8_lossy(&log.0.lock().expect("log buffer")).into_owned();
        (out, text)
    }

    /// I5, Decision 12: a stale entry is a miss with its reason, its re-run
    /// overwrites it, and a re-run whose `hashout` differs from the entry it
    /// replaced logs at `info` and emits `StaleOutputChanged`. One whose
    /// `hashout` is unchanged does neither.
    #[tokio::test]
    async fn rerun_hashout_change_logs_info() -> anyhow::Result<()> {
        const CHANGED: &str = "rebuilt a stale cache entry and its output changed";
        for vary_hashout in [true, false] {
            let store = tempdir()?;
            let path = store.path().join("x");
            let count = SArc::new(AtomicUsize::new(0));
            let mut driver = HostPathDriver::new(count.clone(), vec![path.clone()]);
            driver.vary_hashout = vary_hashout;
            driver.create = true;
            let (engine, _home, addr) = host_path_engine(driver)?;

            run_host_path_target(&engine, engine.new_state(), &addr).await?;
            std::fs::remove_file(&path)?;

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(true, Some(tx));
            let (res, log) =
                capture_info_logs(run_host_path_target(&engine, rs.clone(), &addr)).await;
            res?;
            drop(rs);
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev.kind);
            }

            assert_eq!(count.load(Ordering::SeqCst), 2, "the stale entry re-ran");
            let outcomes: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    BuildEventKind::CacheOutcome {
                        outcome,
                        reason,
                        stale_host_path,
                        ..
                    } => Some((*outcome, reason.clone(), stale_host_path.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                outcomes,
                vec![(
                    hcore::events::CacheOutcomeKind::Miss,
                    Some(crate::engine::host_paths::stale_reason(&path_str(&path))),
                    Some(path_str(&path)),
                )],
                "{events:?}"
            );
            let changed = events.iter().filter(|e| {
                matches!(e, BuildEventKind::StaleOutputChanged { addr: a } if *a == addr.format())
            });
            assert_eq!(
                changed.count(),
                usize::from(vary_hashout),
                "vary_hashout={vary_hashout}: {events:?}"
            );
            assert_eq!(
                log.contains(CHANGED),
                vary_hashout,
                "vary_hashout={vary_hashout}: {log}"
            );

            // The re-run overwrote the entry, and its path exists again: a hit.
            run_host_path_target(&engine, engine.new_state(), &addr).await?;
            assert_eq!(count.load(Ordering::SeqCst), 2, "the rewritten entry hits");
        }
        Ok(())
    }

    /// A stale entry another request is still reading (its result held, so a
    /// riding read on the entry) cannot be rebuilt until that read is
    /// released: the second request waits on the write lock, re-probing the
    /// entry as stale each time it looks. The wait is announced once it
    /// outlasts `RESULT_LOCK_NOTICE` (in-use by readers), and cancelling the
    /// waiter ends it at once, as a cancellation, without running anything.
    #[tokio::test]
    async fn a_stale_wait_on_a_held_entry_is_announced_and_cancellable() -> anyhow::Result<()> {
        let store = tempdir()?;
        let path = store.path().join("x");
        let count = SArc::new(AtomicUsize::new(0));
        let mut driver = HostPathDriver::new(count.clone(), vec![path.clone()]);
        driver.create = true;
        let (engine, _home, addr) = host_path_engine(driver)?;

        let held = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        std::fs::remove_file(&path)?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let waiter = tokio::spawn({
            let (engine, rs, addr) = (engine.clone(), rs.clone(), addr.clone());
            async move { run_host_path_target(&engine, rs, &addr).await }
        });

        let announced = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(ev) = rx.recv().await {
                if let BuildEventKind::ResultLockWaitStart {
                    addr: a,
                    in_use_by_readers,
                    ..
                } = ev.kind
                    && a == addr.format()
                {
                    return Some(in_use_by_readers);
                }
            }
            None
        })
        .await
        .expect("the wait is announced");
        assert_eq!(announced, Some(true), "the wait names the entry's readers");

        rs.ctoken().cancel();
        let res = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("a cancelled wait returns promptly")
            .expect("waiter task");
        let err = res.expect_err("a cancelled wait fails");
        // The lock wait reports a plain "cancelled" under its own context; the
        // engine classifies it by the request's token (`is_cancellation`).
        assert!(
            format!("{err:#}").ends_with("cancelled"),
            "expected a cancellation, got: {err:#}"
        );
        assert_eq!(count.load(Ordering::SeqCst), 1, "the waiter ran nothing");
        drop(held);
        Ok(())
    }

    /// I5: a stale entry's manifest is deleted under the write lock before its
    /// re-run. A re-run that commits a blob and then fails leaves the entry
    /// absent, so the next run misses — not the old manifest naming the new
    /// bytes, live again once the path is back.
    #[tokio::test]
    async fn stale_rerun_failing_after_a_blob_leaves_no_entry() -> anyhow::Result<()> {
        let store = tempdir()?;
        let path = store.path().join("x");
        let count = SArc::new(AtomicUsize::new(0));
        let mut driver = HostPathDriver::new(count.clone(), vec![path.clone()]);
        driver.vary_hashout = true;
        driver.create = true;
        driver.broken_rerun = true;
        let (engine, _home, addr) = host_path_engine(driver)?;

        run_host_path_target(&engine, engine.new_state(), &addr).await?;
        assert_eq!(
            manifests_of(&engine, &addr)?.len(),
            1,
            "the first run wrote"
        );
        std::fs::remove_file(&path)?;

        let err = run_host_path_target(&engine, engine.new_state(), &addr)
            .await
            .expect_err("the re-run's second artifact cannot be written");
        assert!(format!("{err:#}").contains("broken"), "{err:#}");
        assert_eq!(count.load(Ordering::SeqCst), 2, "the stale entry re-ran");
        assert!(path.exists(), "the re-run brought the path back");
        assert!(
            manifests_of(&engine, &addr)?.is_empty(),
            "the stale manifest is gone and the failed re-run committed none"
        );

        // Absent, not live: the next run misses and runs again.
        drop(run_host_path_target(&engine, engine.new_state(), &addr).await);
        assert_eq!(count.load(Ordering::SeqCst), 3, "the next run missed");
        Ok(())
    }

    /// What the target of [`resolve_one_artifact_at_spill`] emits.
    enum SpillOutput {
        /// A container the content scan stores as is (a 2 MiB tar of gzip
        /// payload): the only kind of blob a consumer can open as a file.
        Verbatim,
        /// The raw `hi`, which heph packs itself and always compresses.
        Compressed,
    }

    /// Resolve one cacheable target through the **real** production cache stack
    /// (`Mem(Spill(SQLite, FS))`, mem tier at its default) at the given spill
    /// threshold, and hand back its single result artifact. Held `TempDir` is
    /// returned because the cache lives under it.
    ///
    /// See [`SpillOutput`] for what the target emits.
    async fn resolve_one_artifact_at_spill(
        spill_threshold_bytes: u64,
        output: SpillOutput,
    ) -> (Arc<dyn Content>, tempfile::TempDir) {
        let dir = tempdir().expect("tempdir");
        let container = match output {
            SpillOutput::Verbatim => {
                let src = dir.path().join("container");
                std::fs::create_dir_all(&src).expect("mkdir");
                let (path, _) =
                    crate::engine::cache_codec::tests::tar_of_one(&src, b"\x1f\x8b", 2 << 20);
                Some(SArc::new(path))
            }
            SpillOutput::Compressed => None,
        };
        let mut engine = Engine::new(Config {
            parallelism: None,
            spill_threshold_bytes,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        engine
            .register_driver(move |_| {
                Box::new(BlockingDriver {
                    exec_count: SArc::new(AtomicUsize::new(0)),
                    outputs: SArc::new(vec![("main".to_string(), "out_main".to_string())]),
                    cleanup_thread: None,
                    container: container.clone(),
                    bare_cancel: None,
                })
            })
            .expect("driver");
        let addr = Addr::new(PkgBuf::from("pkg"), "a".to_string(), Default::default());
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "blocking".to_string(),
            ..Default::default()
        };
        engine
            .register_provider(move |_| Box::new(OneTargetProvider { spec }))
            .expect("provider");
        let engine = Arc::new(engine);

        let r = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("resolves");
        assert_eq!(r.artifacts.len(), 1, "the single output is surfaced");
        (Arc::clone(&r.artifacts[0]), dir)
    }

    /// The direct-open fast path, end to end through the real cache stack.
    ///
    /// Every tier has to answer for a consumer to get anything: the artifact is
    /// a `GuardedArtifact` over a `CacheArtifact` over `Mem(Spill(SQLite, FS))`,
    /// and a single tier defaulting to `None` — as all of them did — turns the
    /// whole path off with nothing failing. The unit tests pin the tiers; this
    /// pins that they compose, which is the property that was actually broken.
    ///
    /// The spill threshold is lowered to 64 bytes so the 2 MiB container lands
    /// in the FS blob store (at the default 8 MiB it would stay in sqlite). The
    /// mem tier is left at
    /// its default — it is what production runs, and it is the tier sitting on
    /// top of the answer. The container is one stored verbatim: a compressed
    /// blob has no file of decoded bytes to hand out (see the test below).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cached_artifact_exposes_its_blob_file_for_direct_open() {
        let (artifact, _dir) = resolve_one_artifact_at_spill(64, SpillOutput::Verbatim).await;

        let path = artifact
            .file_path()
            .expect("a spilled cache blob must reach the consumer as a path");
        let via_path = std::fs::read(&path).expect("open the cache blob directly");
        assert!(!via_path.is_empty(), "the path must name the real blob");

        // Same bytes either way — the fast path is a different route to the
        // artifact, not a different artifact.
        let mut via_stream = Vec::new();
        std::io::Read::read_to_end(&mut artifact.reader().expect("reader"), &mut via_stream)
            .expect("stream the artifact");
        assert_eq!(
            via_path, via_stream,
            "direct open and the byte stream must serve the same artifact"
        );
    }

    /// The other half of the direct-open contract: a compressed blob reports
    /// no file even when it is spilled to one, because that file holds zstd
    /// bytes, not the artifact — a consumer that opened it would read garbage
    /// as a tar. It must still stream the decoded artifact, and its seekable
    /// reader serves the decoded tar too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_compressed_cached_artifact_reports_no_file_and_streams_decoded() {
        let (artifact, _dir) = resolve_one_artifact_at_spill(1, SpillOutput::Compressed).await;

        assert!(
            artifact.file_path().is_none(),
            "a compressed blob's file is not the artifact"
        );
        let entries: Vec<_> = artifact
            .walk()
            .expect("walk")
            .map(|e| e.expect("entry").path)
            .collect();
        assert_eq!(
            entries,
            [std::path::PathBuf::from("out_main")],
            "the stream decodes to the packed tar"
        );
        let seekable = artifact
            .seekable_reader()
            .expect("seekable")
            .expect("a compressed blob seeks through its seek table");
        let index =
            hcore::hartifactcontent::tar_index::TarIndex::build(seekable).expect("tar index");
        assert_eq!(index.entry_paths(), entries, "the index sees the same tar");
    }

    /// The property that makes handing out a bare `PathBuf` safe at all: an fd
    /// opened from it keeps serving the bytes it was opened on, even after the
    /// same cache key is rewritten underneath it.
    ///
    /// This is the half of the safety argument that is not about locking.
    /// `AtomicFileWriter` finishes by `rename`ing over the destination, so a
    /// rewrite (a lazy remote-cache pull, a rebuild) swaps the *inode* the path
    /// names while an already-open fd keeps the old one alive — POSIX unlink
    /// semantics, identical on all three supported targets. Without that, a
    /// consumer that opened the file could observe a torn mix of two revisions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_fd_opened_from_the_path_survives_the_blob_being_rewritten() {
        let (artifact, _dir) = resolve_one_artifact_at_spill(64, SpillOutput::Verbatim).await;
        let path = artifact.file_path().expect("spilled blob has a path");

        let mut fd = std::fs::File::open(&path).expect("open before the rewrite");
        let original = std::fs::read(&path).expect("read blob");

        // Replace the blob the way the cache does — write a sibling, rename over.
        let tmp = path.with_extension("rewrite");
        std::fs::write(&tmp, b"a completely different revision").expect("write");
        std::fs::rename(&tmp, &path).expect("rename over the live blob");

        let mut held = Vec::new();
        std::io::Read::read_to_end(&mut fd, &mut held).expect("read through the held fd");
        assert_eq!(
            held, original,
            "the open fd must still serve the revision it was opened on"
        );
        assert_ne!(
            std::fs::read(&path).expect("read"),
            original,
            "precondition: the path itself now names different bytes"
        );
    }

    /// The shape ~every production artifact actually has, which the test above
    /// does not cover: at the **default** spill threshold a small artifact is a
    /// sqlite row with no file anywhere, so the honest answer is `None` and the
    /// consumer must fall back to the byte stream.
    ///
    /// This is the direction that turns a working read into a hard error if it
    /// regresses — a consumer opens what it is handed and never falls back — and
    /// it is exactly what a well-meaning "optimization" in the mem tier (answer
    /// from residency!) would break, with every other test in this area still
    /// green. `_golist`, the only artifact plugin-go reads across the seam, takes
    /// this branch and never the one above.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_small_cached_artifact_reports_no_file_and_still_streams() {
        // Verbatim, so the only reason there is no file is the threshold.
        let (artifact, _dir) = resolve_one_artifact_at_spill(
            crate::engine::config::DEFAULT_SPILL_THRESHOLD_BYTES,
            SpillOutput::Verbatim,
        )
        .await;

        assert!(
            artifact.file_path().is_none(),
            "a sub-threshold blob lives in sqlite; naming a path would be naming nothing"
        );

        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut artifact.reader().expect("reader"), &mut bytes)
            .expect("stream the artifact");
        assert!(
            !bytes.is_empty(),
            "the stream must still serve the artifact when there is no file"
        );
    }

    /// P6.2: each background job class must reach its own lane.
    ///
    /// The two `Lane::` literals — the sandbox rmdir in `execute_cache`'s
    /// `defer!` and the batched post-write trim in `DeferredTrims::drop` — are the
    /// whole of the routing decision, and every other lane test drives `enqueue`
    /// with a lane the test itself supplies. Swap those two literals and the lanes
    /// invert while the rest of the suite stays green.
    ///
    /// Asserted on the *thread each job actually ran on*, not on the argument
    /// passed to `enqueue`, so a `sender()` that ignored its lane would fail here
    /// too. `Thread::name` reports the requested name on every supported target
    /// (Linux's 16-byte `PR_SET_NAME` truncation affects `/proc`, not this).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn each_background_job_class_runs_on_its_own_lane() {
        use crate::engine::local_cache_test_double::ForwardingCache;

        let exec_count = SArc::new(AtomicUsize::new(0));
        let rmdir_thread: SArc<std::sync::OnceLock<String>> = SArc::new(std::sync::OnceLock::new());
        let trim_thread: SArc<std::sync::OnceLock<String>> = SArc::new(std::sync::OnceLock::new());
        let wrap_trim = SArc::clone(&trim_thread);
        let (engine, _dir, addr) = blocking_engine_full(
            SArc::clone(&exec_count),
            vec![("main".to_string(), "out".to_string())],
            "p62_lane_routing",
            Some(SArc::clone(&rmdir_thread)),
            Some(&|inner| {
                // Records the thread of the first `list_target_entries` call.
                // In this test that call can only come from
                // `try_trim_after_write`, which starts with an unlocked
                // revision count — so it is reached whether or not the trim
                // goes on to take the write lock.
                SArc::new(ForwardingCache::new(inner).on_list_target_entries({
                    let wrap_trim = SArc::clone(&wrap_trim);
                    move |_| {
                        drop(
                            wrap_trim.set(
                                std::thread::current()
                                    .name()
                                    .unwrap_or("<unnamed>")
                                    .to_string(),
                            ),
                        );
                    }
                }))
            }),
        )
        .expect("engine");

        let rs = engine.new_state();
        engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("cold build resolves");
        assert_eq!(exec_count.load(Ordering::SeqCst), 1, "target executed once");

        // The trim is only *submitted* when the request state drops, so it cannot
        // have run yet. This is the deferral the lane split has to compose with —
        // if it ever regresses to running inline, the assertion below would be
        // measuring the calling thread instead of a lane.
        assert!(
            trim_thread.get().is_none(),
            "post-write trim must not run before the request state drops"
        );

        // Releases the request, which submits the trim batch, then waits for both
        // lanes to drain through the counter they share.
        drain_bg(rs).await;

        assert_eq!(
            rmdir_thread.get().map(String::as_str),
            Some("heph-sandbox-cleaner"),
            "the sandbox rmdir must run on the reclaim lane"
        );
        assert_eq!(
            trim_thread.get().map(String::as_str),
            Some("heph-cache-gc"),
            "the batched post-write cache.history trim must run on the bookkeeping lane"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_addr_two_output_variants_resolve_concurrently_completes() {
        // Reproduction. Two distinct `mem_result` cells for one addr — `All` and
        // `Exact["main"]` — both keep the produced artifact and so both hold a
        // riding read. On a cold cache the shared (memoized) meta wakes both at
        // once; both take coexisting shared reads, both miss, both then contend
        // the exclusive per-addr write. Pre-fix, the write-waiter blocks forever
        // on the sibling's riding read (single-process self-deadlock). Post-fix,
        // the addr-keyed `mem_locked_result` single-flight hands both callers one
        // shared read, so they complete.
        let exec_count = SArc::new(AtomicUsize::new(0));
        let (engine, _dir, addr) = blocking_engine(SArc::clone(&exec_count)).expect("engine");
        let rs = engine.new_state();

        let t1 = tokio::spawn(enclose!((engine, rs, addr) async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
        }));
        let t2 = tokio::spawn(enclose!((engine, rs, addr) async move {
            engine
                .result_addr(
                    rs,
                    &addr,
                    OutputMatcher::Exact(vec!["main".to_string()]),
                    &ResultOptions::default(),
                )
                .await
        }));

        let (j1, j2) = tokio::time::timeout(Duration::from_secs(5), async {
            (t1.await.expect("t1 join"), t2.await.expect("t2 join"))
        })
        .await
        .expect("resolves must not self-deadlock on the per-addr result lock");

        let all = j1.expect("All variant resolves");
        let exact = j2.expect("Exact[main] variant resolves");
        assert_eq!(all.artifacts.len(), 1, "All must surface the 'main' output");
        assert_eq!(
            exact.artifacts.len(),
            1,
            "Exact[main] must surface the 'main' output"
        );
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "execute must be single-flighted across both output variants"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn distinct_requests_same_addr_share_cache_and_complete() {
        // The single-flight is per-`RequestStateData`: two separate requests get
        // separate `mem_locked_result` cells and still go through the real flock.
        // That's legitimate cross-request serialization (not the self-deadlock):
        // both complete, and the second hits the shared on-disk cache (keyed by
        // hashin), so execute runs exactly once across the two requests.
        let exec_count = SArc::new(AtomicUsize::new(0));
        let (engine, _dir, addr) = blocking_engine(SArc::clone(&exec_count)).expect("engine");

        let first = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("first request resolves");
        let second = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("second request resolves");

        assert_eq!(first.artifacts.len(), 1);
        assert_eq!(second.artifacts.len(), 1);
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "second request must hit the cross-request on-disk cache, not re-execute"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn zero_output_cacheable_target_hits_cache_on_second_run() {
        // Regression: a cacheable target that produces NO artifacts (a gate/check
        // like `go_lint_gate` / `go_format_check`) must still write a manifest so
        // a later run is a cache hit. Pre-fix, `execute_and_cache_inner` skipped
        // `cache_locally` whenever there was nothing to store, so no manifest was
        // ever written and every run re-executed ("0 cached").
        let exec_count = SArc::new(AtomicUsize::new(0));
        let (engine, _dir, addr) =
            blocking_engine_outputs(SArc::clone(&exec_count), vec![]).expect("engine");

        let first = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("first run resolves");
        let second = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("second run resolves");

        assert!(first.artifacts.is_empty(), "target declares no outputs");
        assert!(second.artifacts.is_empty(), "target declares no outputs");
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "second run must hit the cache, not re-execute a zero-output target"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_hit_pulls_only_requested_output_not_every_group() {
        // Lazy-pull invariant: requesting one output group must NOT require the
        // other groups' blobs to be present. A target with two outputs (`main`,
        // `extra`) is built once; we then delete `extra`'s blob locally (the
        // manifest stays — modelling a partial/remote cache that only pulled
        // `main`). A fresh request for just `main` must hit the cache and return
        // it WITHOUT re-executing. The earlier all-outputs resolution would have
        // missed here (every group's blob required present) and re-run execute.
        let exec_count = SArc::new(AtomicUsize::new(0));
        let (engine, _dir, addr) = blocking_engine_outputs(
            SArc::clone(&exec_count),
            vec![
                ("main".to_string(), "out_main".to_string()),
                ("extra".to_string(), "out_extra".to_string()),
            ],
        )
        .expect("engine");

        // Build everything once (both blobs + manifest now cached locally).
        let built = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("initial build resolves");
        assert_eq!(built.artifacts.len(), 2, "All surfaces both output groups");
        assert_eq!(exec_count.load(Ordering::SeqCst), 1);

        // Drop the `extra` group's blob, keeping the manifest (partial cache).
        // Derive the cache key from `meta` (the input hash — computed from inputs,
        // no cache read) rather than enumerating the cache: the sqlite writer is
        // async and a fresh read connection may not yet see the just-written rows.
        let hashin = Arc::clone(&engine)
            .meta(engine.new_state(), &addr)
            .await
            .expect("meta")
            .hashin;
        engine
            .local_cache
            .delete(&addr, &hashin, "out_extra")
            .expect("delete extra blob");

        // Request only `main` in a fresh request: must hit, not re-execute.
        let r = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::Exact(vec!["main".to_string()]),
                &ResultOptions::default(),
            )
            .await
            .expect("Exact[main] resolves against the partial cache");
        assert_eq!(
            r.artifacts.len(),
            1,
            "only the requested 'main' is surfaced"
        );
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "requesting one output must not re-execute just because another \
             group's blob is absent — the pull stays lazy"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cache_hit_reads_manifest_once() {
        // T1.1: on a full cache hit the manifest must be read + deserialized
        // EXACTLY ONCE and reused for the per-caller output read. Pre-fix the
        // presence-probe and the per-caller read each parsed the manifest (two
        // backend reads per hit); now the probe stashes the parsed manifest on
        // `LockedResolution` and the caller filters its outputs from it.
        use crate::engine::local_cache::is_manifest_name;
        use crate::engine::local_cache_test_double::ForwardingCache;

        let dir = tempdir().expect("tempdir");
        let mut engine = Engine::new(Config {
            parallelism: None,
            // sqlite-direct (no in-memory tier) so every manifest read reaches the
            // counter instead of being served from an LRU on the second touch.
            mem_cache: crate::engine::MemCacheOptions {
                capacity_bytes: 0,
                ..Default::default()
            },
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let manifest_reads = SArc::new(AtomicUsize::new(0));
        engine.local_cache =
            SArc::new(ForwardingCache::new(engine.local_cache.clone()).on_reader({
                let manifest_reads = SArc::clone(&manifest_reads);
                // Every manifest name, misses included: a hit on a v2 revision
                // must not also probe for a v1 manifest.
                move |_, _, name| {
                    if is_manifest_name(name) {
                        manifest_reads.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        let exec_count = SArc::new(AtomicUsize::new(0));
        engine
            .register_driver(enclose!(
                (exec_count) | _ | {
                    Box::new(BlockingDriver {
                        exec_count,
                        outputs: SArc::new(vec![("main".to_string(), "out".to_string())]),
                        cleanup_thread: None,
                        container: None,
                        bare_cancel: None,
                    })
                }
            ))
            .expect("driver");
        let addr = Addr::new(PkgBuf::from("pkg"), "a".to_string(), Default::default());
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: "blocking".to_string(),
            ..Default::default()
        };
        engine
            .register_provider(move |_| Box::new(OneTargetProvider { spec }))
            .expect("provider");
        let engine = Arc::new(engine);

        // Cold build: writes the manifest + blob. (Miss path reads happen here;
        // we only assert on the subsequent hit.)
        let cold_rs = engine.new_state();
        engine
            .clone()
            .result_addr(
                cold_rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("initial build resolves");
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "cold build executes once"
        );

        // The cold build's cache write records a fire-and-forget history-trim GC
        // on the background lane (see `try_trim_after_write`), which itself reads
        // the manifest. Drain it before resetting the counter so that lagging read
        // is never attributed to the hit below — otherwise the count races to 2.
        // The trim is only *submitted* when the request state drops, and holds a
        // background slot until then, so the request goes first.
        drain_bg(cold_rs).await;

        // Fresh request → full cache hit. The manifest backing read must happen
        // exactly once for the whole resolution.
        manifest_reads.store(0, Ordering::SeqCst);
        let r = engine
            .clone()
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("warm request hits the cache");
        assert_eq!(r.artifacts.len(), 1, "the single output is surfaced");
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "warm request must not re-execute"
        );
        assert_eq!(
            manifest_reads.load(Ordering::SeqCst),
            1,
            "the manifest must be read + parsed exactly once per cache hit, not twice"
        );
    }

    // ─── Codegen write-back / fixpoint / frozen ──────────────────────────────

    /// Engine wired with the exec driver AND the `@heph/fs` provider+driver, so
    /// the `//@heph/introspect:outputs` magic input resolves. Returns the engine
    /// and the workspace-root `TempDir` (which doubles as the home/cache root).
    fn engine_with_home_fs(
        targets: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        engine_with_home_fs_with(targets, |_, _| {})
    }

    /// [`engine_with_home_fs`], with `configure` run over the engine and the
    /// workspace root before the engine is shared — for a test-only hook that
    /// needs `&mut Engine`.
    fn engine_with_home_fs_with(
        targets: Vec<pluginstatictarget::Target>,
        configure: impl FnOnce(&mut Engine, &std::path::Path),
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        // `bash` driver wraps the `run` string into `bash -u -e -c <script>`,
        // so codegen targets can run real shell. The `@heph/fs` provider+driver
        // (auto-registered by `Engine::new`) resolves the synthesized
        // introspect-outputs inputs.
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        configure(&mut engine, root.path());
        Ok((Arc::new(engine), root))
    }

    /// A codegen target: `out` group `""` over `paths`, the given `codegen` mode
    /// (`"copy"`/`"in_place"`), depending on the magic introspect-outputs input
    /// so its declared output paths become `@heph/fs` inputs. Runs under the
    /// `bash` driver so `run` may be a shell script (cwd = sandbox `ws/<pkg>`).
    fn codegen_run_target(
        addr: &str,
        codegen: &str,
        paths: &[&str],
        run: &str,
    ) -> pluginstatictarget::Target {
        let mut out = HashMap::new();
        out.insert(
            "".to_string(),
            paths.iter().map(|s| s.to_string()).collect(),
        );
        let mut deps = HashMap::new();
        deps.insert(
            "".to_string(),
            vec!["//@heph/introspect:outputs".to_string()],
        );
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "bash".to_string(),
            run: Some(run.to_string()),
            out,
            codegen: Some(codegen.to_string()),
            deps,
            labels: vec![],
            ..Default::default()
        }
    }

    /// Like [`codegen_run_target`] but with extra deps beyond the introspect
    /// target — used to put a *cacheable* sibling in an in_place target's dep
    /// closure.
    fn codegen_run_target_with_deps(
        addr: &str,
        codegen: &str,
        paths: &[&str],
        run: &str,
        extra_deps: &[&str],
    ) -> pluginstatictarget::Target {
        let mut t = codegen_run_target(addr, codegen, paths, run);
        if let Some(d) = t.deps.get_mut("") {
            d.extend(extra_deps.iter().map(|s| (*s).to_string()));
        }
        t
    }

    /// Cacheable bash target that takes `deps` and does nothing else. Its `hashin`
    /// therefore tracks those deps exactly.
    fn bash_target(addr: &str, deps: &[&str]) -> pluginstatictarget::Target {
        let mut deps_map = HashMap::new();
        deps_map.insert(
            "".to_string(),
            deps.iter().map(|s| (*s).to_string()).collect(),
        );
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "bash".to_string(),
            run: Some("true".to_string()),
            out: HashMap::new(),
            codegen: None,
            deps: deps_map,
            labels: vec![],
            ..Default::default()
        }
    }

    /// The invariant behind the fix, on its own: a hash-only request answers
    /// `HashUnknownError` for a cacheable target it is not already cached for,
    /// rather than taking the exclusive per-addr lock to build it.
    ///
    /// This is what makes nesting one inside a live resolution safe — the nested
    /// request shares the engine's single `ResultLock` with its caller but not
    /// the `mem_locked_result` memoizer that makes per-addr acquisition
    /// idempotent, so any write acquire is a self-deadlock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_hash_only_request_refuses_to_build_instead_of_locking() -> anyhow::Result<()> {
        // `meta` hashes a target from its INPUTS, so the uncached cacheable
        // target has to be a dep — that is the one a real recompute would build.
        let (engine, _root) = engine_with_home(vec![
            static_target("//pkg:dep", &[], &[]),
            static_target("//pkg:top", &[], &["//pkg:dep"]),
        ])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:top")?;

        // Nothing is cached yet, so resolving for real would execute `//pkg:dep`.
        let err = Arc::clone(&engine)
            .meta(
                engine.new_hash_only_state(addr.clone(), Default::default()),
                &addr,
            )
            .await
            .err()
            .expect("a hash-only request must not build an uncached target");
        assert!(
            downcast_chain_ref::<HashUnknownError>(&err).is_some(),
            "expected HashUnknownError, got: {err:#}"
        );

        // And it is not a blanket refusal: once the target IS cached, the same
        // hash-only request answers from the cache under a shared read.
        let rs = engine.new_state();
        Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("real resolve");
        drop(rs);
        Arc::clone(&engine)
            .meta(
                engine.new_hash_only_state(addr.clone(), Default::default()),
                &addr,
            )
            .await
            .expect("a cached target is answerable without building");
        Ok(())
    }

    /// A hash-only probe that hits the cache must not report that hit.
    ///
    /// These are nested recomputes (the in_place write-back guard and fixpoint
    /// re-deriving a `hashin`), not resolutions anyone asked for, and the real
    /// request wrapping them probes the same addrs itself. They carry no event
    /// sender, so the TUI and the CI summary never saw them — but hooks are
    /// dispatched regardless of the sender, so telemetry and the GHA summary
    /// counted each nested probe as another cache hit.
    #[tokio::test]
    async fn hash_only_probes_do_not_report_cache_hits_to_hooks() -> anyhow::Result<()> {
        use crate::engine::hook::Hook;

        /// Counts `LocalCacheHit` tier events and `CacheOutcome`s separately.
        #[derive(Default)]
        struct HitCounter(
            std::sync::atomic::AtomicUsize,
            std::sync::atomic::AtomicUsize,
        );
        impl Hook for HitCounter {
            fn name(&self) -> String {
                "hit-counter".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                match ev.kind {
                    BuildEventKind::LocalCacheHit { .. } => {
                        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    BuildEventKind::CacheOutcome { .. } => {
                        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            fn on_close(&self) {}
        }

        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        // A dep is what makes the probe run at all: `meta` hashes a target from
        // its inputs, so it resolves `//pkg:dep` for its `hashout` — and that
        // resolution is what probes the cache under the hash-only request.
        let provider = pluginstatictarget::Provider::new(vec![
            static_target("//pkg:dep", &[], &[]),
            static_target("//pkg:top", &[], &["//pkg:dep"]),
        ])?;
        engine.register_provider(move |_| Box::new(provider))?;
        let counter = Arc::new(HitCounter::default());
        engine.register_hook(Arc::clone(&counter) as Arc<dyn Hook>)?;
        let engine = Arc::new(engine);
        let addr = hmodel::htaddr::parse_addr("//pkg:top")?;
        let outcomes = || counter.1.load(std::sync::atomic::Ordering::Relaxed);

        // A hash-only probe on a cold engine: whatever it answers (it may well
        // be "hash unknown"), it settles no target's cache outcome.
        let _ = Arc::clone(&engine)
            .meta(
                engine.new_hash_only_state(addr.clone(), Default::default()),
                &addr,
            )
            .await;
        assert_eq!(
            outcomes(),
            0,
            "a cold hash-only probe must not report a cache outcome"
        );

        // Warm the cache; the cold run reports no hit.
        let rs = engine.new_state();
        Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("cold resolve");
        drop(rs);
        let hits = || counter.0.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(hits(), 0, "a cold resolve reports no cache hit");
        assert_eq!(outcomes(), 2, "a cold resolve reports one miss per target");

        // Hash-only probes hit the cache — and stay silent about it.
        for _ in 0..3 {
            Arc::clone(&engine)
                .meta(
                    engine.new_hash_only_state(addr.clone(), Default::default()),
                    &addr,
                )
                .await
                .expect("cached target answerable without building");
        }
        assert_eq!(hits(), 0, "hash-only probes must not report cache hits");
        assert_eq!(
            outcomes(),
            2,
            "hash-only probes must not report cache outcomes"
        );

        // A real warm resolve still does — one per cached target it resolves.
        let rs = engine.new_state();
        Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .expect("warm resolve");
        drop(rs);
        assert_eq!(
            hits(),
            2,
            "a real warm resolve reports one hit per cached target (top + dep)"
        );
        assert_eq!(
            outcomes(),
            4,
            "a real warm resolve reports one outcome per cached target (top + dep)"
        );
        Ok(())
    }

    /// An in_place target whose dep closure contains a **cacheable** target
    /// hashing the same file it rewrites must not deadlock against itself.
    ///
    /// `maybe_store_fixpoint` recomputes the target's `hashin` on a *fresh*
    /// `RequestState` — deliberately, so the `@heph/fs` inputs re-read the
    /// just-written tree. But the outer request is still holding a riding **read**
    /// guard on every cacheable addr it resolved, including `//pkg:probe`. The
    /// write-back changed `in.txt`, so on the fresh request `//pkg:probe` hashes
    /// differently, misses, and asks for the exclusive **write** lock on an addr
    /// the outer request will not release until this call returns. The fresh
    /// request also runs on its own uncancelled token, so Ctrl-C cannot break it.
    ///
    /// `go_lint_fix` is exactly this shape: an in_place fixer over the same files
    /// its cacheable analyze dep hashes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_place_fixpoint_does_not_deadlock_on_a_cacheable_dep_it_rewrote()
    -> anyhow::Result<()> {
        let src = hbuiltins::pluginfs::file_addr("pkg/in.txt").format();
        let (engine, root) = engine_with_home_fs(vec![
            bash_target("//pkg:probe", &[&src]),
            codegen_run_target_with_deps(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                &["//pkg:probe"],
            ),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        // Lowercase and newline-less, so run 1 provably changes the bytes — which
        // is what moves `//pkg:probe`'s hashin on the fixpoint recompute.
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (res, _events) = tokio::time::timeout(
            Duration::from_secs(60),
            resolve_collecting_events(&engine, &addr),
        )
        .await
        .expect("in_place fixpoint recompute deadlocked against its own riding read locks");
        res.expect("fmt resolves");

        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "the in_place write-back must still land",
        );
        Ok(())
    }

    /// A write-back-guard failure must land in the failure registry — not just
    /// the event stream.
    ///
    /// The bug this pins: a guard failure that showed in the TUI's failed tab
    /// (events) while the run exited with an empty registry and nothing printed.
    ///
    /// The *trigger* changed with the guard's contract. It used to mutate a
    /// cacheable **dependency's** input mid-run, which made the guard's whole-
    /// `hashin` recompute fail with a `HashUnknownError` marker in its chain —
    /// a marker `classify_failure` deliberately never records. The guard now
    /// asks only about the files it is about to overwrite
    /// ([`Engine::check_in_place_inputs_unchanged`]), so a moved *dep* no longer
    /// fails it at all — see
    /// `a_moved_dependency_no_longer_blocks_the_write_back`, which pins that
    /// deliberate narrowing. So this mutates the in_place file itself, which is
    /// what the guard is for, and still asserts the two things that were broken:
    /// the failure is recorded, and the tree is not touched.
    ///
    /// The marker route is no longer reachable from here — the guard resolves
    /// only cache-off `@heph/fs` targets now, and those never miss at a hash —
    /// but the seal is kept in the guard as defence, not decoration.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_place_guard_failure_is_recorded_not_just_evented() -> anyhow::Result<()> {
        let escape = tempdir()?;
        let started = escape.path().join("started");
        let release = escape.path().join("release");
        let src = hbuiltins::pluginfs::file_addr("pkg/other.txt").format();
        let (engine, root) = engine_with_home_fs(vec![
            // Cacheable dep hashing a file the test mutates mid-run.
            bash_target("//pkg:probe", &[&src]),
            codegen_run_target_with_deps(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                &format!(
                    "touch {started}; until [ -f {release} ]; do sleep 0.05; done; \
                     printf '%s\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                    started = started.display(),
                    release = release.display(),
                ),
                &["//pkg:probe"],
            ),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("other.txt"), b"v1")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let rs = engine.new_state();
        let resolve = tokio::spawn(enclose!((engine, rs) async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
        }));

        // The run is provably in flight; move the very file the target is about
        // to overwrite, then let it finish. The guard re-reads that file and
        // sees a hash the run never transformed.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "run never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::write(pkg_dir.join("in.txt"), b"edited by someone else")?;
        std::fs::write(&release, b"go")?;

        let res = tokio::time::timeout(Duration::from_secs(60), resolve)
            .await
            .expect("run must finish")
            .expect("join");
        res.err()
            .expect("the guard must refuse: it cannot confirm the tree");

        let failures = rs.take_failures();
        assert_eq!(
            failures.len(),
            1,
            "the guard failure must be recorded so the exit path renders it"
        );
        assert_eq!(failures[0].addr.format(), "//pkg:fmt");
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"edited by someone else",
            "a refused write-back must leave the newer bytes alone"
        );
        Ok(())
    }

    /// A moved **dependency** no longer blocks an in_place write-back.
    ///
    /// This is the one behaviour the narrowed guard gives up, and it is given up
    /// on purpose, so it is pinned rather than left to be rediscovered. The guard
    /// protects the files a target is about to *overwrite*; a target does not
    /// overwrite its dependency. A dep that moved mid-run makes this target's
    /// output stale, which the next run recomputes — it does not destroy
    /// anything, which is what the guard is for.
    ///
    /// The old whole-`hashin` recompute failed here, and paid for that by
    /// re-resolving the target's entire transitive closure under a fresh request
    /// on *every* in_place target of *every* run, cache hits included: 45.5s
    /// against 8.8s on a fully cached 2000-package run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_moved_dependency_no_longer_blocks_the_write_back() -> anyhow::Result<()> {
        let escape = tempdir()?;
        let started = escape.path().join("started");
        let release = escape.path().join("release");
        let src = hbuiltins::pluginfs::file_addr("pkg/other.txt").format();
        let (engine, root) = engine_with_home_fs(vec![
            bash_target("//pkg:probe", &[&src]),
            codegen_run_target_with_deps(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                &format!(
                    "touch {started}; until [ -f {release} ]; do sleep 0.05; done; \
                     printf '%s\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                    started = started.display(),
                    release = release.display(),
                ),
                &["//pkg:probe"],
            ),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("other.txt"), b"v1")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let rs = engine.new_state();
        let resolve = tokio::spawn(enclose!((engine, rs) async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
        }));

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "run never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The dep's input moves — NOT the file being overwritten.
        std::fs::write(pkg_dir.join("other.txt"), b"v2")?;
        std::fs::write(&release, b"go")?;

        let res = tokio::time::timeout(Duration::from_secs(60), resolve)
            .await
            .expect("run must finish")
            .expect("join");
        res.expect("a moved dep must not fail the write-back");
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "the write-back must land: nothing it overwrites has changed"
        );
        Ok(())
    }

    /// in_place does NOT restrict outputs to pre-existing inputs: a run that
    /// creates a net-new file matching its output glob succeeds and the file is
    /// written back to the tree. (The mode distinction is `copy` = generated /
    /// gitignored / glob-excluded vs `in_place` = committed / globbable — not
    /// "may only touch existing files".)
    #[tokio::test]
    async fn in_place_allows_net_new_files() -> anyhow::Result<()> {
        // out glob `pkg/*.txt`; nothing on disk → empty input set. The run script
        // (cwd = ws_dir/pkg) creates `created.txt`, a net-new output file.
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:gen",
            "in_place",
            &["*.txt"],
            "echo hi > created.txt",
        )])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:gen")?;

        let (res, _events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("in_place target may emit net-new files");
        assert_eq!(
            std::fs::read(root.path().join("pkg/created.txt"))?,
            b"hi\n",
            "net-new in_place output must be written back to the tree",
        );
        Ok(())
    }

    /// The on-disk exec bit is part of the `@heph/fs` (content + exec-bit) input
    /// hash, so the in_place write-back must apply the generated artifact's `x`
    /// even when the bytes are unchanged — otherwise a `+x`-only change never
    /// lands on disk and the recomputed fixpoint key would disagree with what ran.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_back_applies_exec_bit_on_unchanged_content() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:mkexec",
            "in_place",
            &["*.sh"],
            // Rewrite identical bytes, then mark the file executable in the
            // sandbox. The bytes match what's already on disk, so write-back
            // takes the unchanged path; only the exec bit differs and must be
            // reconciled onto the tree.
            "printf 'echo hi\\n' > run.sh && chmod +x run.sh",
        )])?;
        // Seed the exact bytes the run produces, but non-executable.
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        let script = pkg_dir.join("run.sh");
        std::fs::write(&script, b"echo hi\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))?;

        let addr = hmodel::htaddr::parse_addr("//pkg:mkexec")?;
        let (res, _events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("mkexec target resolves");

        let mode = std::fs::metadata(&script)?.permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "write-back must apply the exec bit even when content is unchanged (mode {mode:o})",
        );
        Ok(())
    }

    /// The hash the fixpoint check expects for a written path folds the exec
    /// bit the write-back set, not only the bytes: a transform that rewrites a
    /// script and marks it executable keeps its fixpoint.
    ///
    /// The content changes too, and with it the size, on purpose: `@heph/fs`
    /// revalidates a file by `(size, mtime)`, so a chmod-only write would be
    /// re-read from the walker's cache with the old bit, the recompute would
    /// land on the primary key, and the check under test would never run.
    #[cfg(unix)]
    #[tokio::test]
    async fn fixpoint_folds_the_exec_bit_the_write_back_set() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:mkexec",
            "in_place",
            &["*.sh"],
            "printf 'echo hello\\n' > run.sh && chmod +x run.sh",
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        let script = pkg_dir.join("run.sh");
        std::fs::write(&script, b"echo hi\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))?;

        let addr = hmodel::htaddr::parse_addr("//pkg:mkexec")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:mkexec"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(&script)?, b"echo hello\n");
        let mode = std::fs::metadata(&script)?.permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "write-back must set the exec bit (mode {mode:o})"
        );

        // The tree no longer hashes to the primary key, so only a stored
        // fixpoint can make this run a hit.
        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:mkexec"),
            0,
            "a write-back that set the exec bit must keep the fixpoint: {ev2:?}"
        );
        Ok(())
    }

    /// The headline guarantee: re-running an idempotent in_place transform over
    /// the already-transformed tree is a no-op cache hit (no re-execution).
    ///
    /// Run 1 normalizes a lowercase, newline-less source into uppercase-with-
    /// trailing-newline, writes it back, and registers a fixpoint cache revision
    /// keyed on the post-write-back tree state. Run 2 reads the now-normalized
    /// tree and must HIT the cache — the `fmt` target emits no `ExecuteStart`.
    /// (The `@heph/fs` *inputs* are still re-read each run, so we assert
    /// specifically that the `fmt` target did not execute.)
    ///
    /// The transform changes the file CONTENT on run 1 (`hello` → `HELLO\n`), so
    /// the fixpoint key provably differs from the primary key — `@heph/fs` hashes
    /// by (content, exec-bit), and the changed bytes alone separate the two keys.
    /// This makes the stored fixpoint revision observable (≥ 2 cache revisions).
    #[tokio::test]
    async fn fixpoint_hit() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:fmt",
            "in_place",
            // Package-relative; stored as `FilePath(pkg/in.txt)`.
            &["in.txt"],
            // cwd = ws/pkg. Uppercase + ensure exactly one trailing newline. The
            // command substitution strips trailing newlines, `printf '%s\n'`
            // re-adds one, so f(f(x)) == f(x); on the FIRST run over a newline-
            // less lowercase seed it also changes the content.
            "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
        )])?;
        // Seed a lowercase, newline-less source → run 1 yields "HELLO\n", a
        // guaranteed content change (case + trailing newline).
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let fmt = addr.format();
        let fmt_executed = |evs: &[BuildEvent]| {
            evs.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if *addr == fmt),
            )
        };

        // Run 1: executes, writes back the normalized file, stores the fixpoint.
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first.expect("first resolve must succeed");
        assert!(fmt_executed(&ev1), "first run must execute, got {ev1:?}");
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "in_place run 1 must transform the tree file"
        );
        // Run 2: reads the already-transformed tree → fixpoint cache hit.
        // Because the transform changed the file CONTENT, run 2's hashin (over the
        // uppercased bytes) can only match the fixpoint revision, never the
        // primary (which is keyed over the lowercase seed). So "no execute on run
        // 2" is proof that the fixpoint revision was stored — no need to count
        // cache entries (the background GC may legitimately reclaim the now-stale
        // primary once the fixpoint exists).
        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second.expect("second resolve must succeed");
        assert!(
            !fmt_executed(&ev2),
            "second run over the transformed tree must be a cache hit (no execute), got {ev2:?}"
        );
        assert!(
            ev2.iter()
                .any(|e| matches!(&e.kind, BuildEventKind::LocalCacheHit { addr } if *addr == fmt)),
            "second run must record a local cache hit for fmt, got {ev2:?}"
        );
        // The tree is unchanged by the no-op second run.
        assert_eq!(std::fs::read(pkg_dir.join("in.txt"))?, b"HELLO\n");
        Ok(())
    }

    /// D6: the fixpoint compares each input's keyed record, as the key does.
    ///
    /// `//pkg:fmt` (in_place, over `@heph/fs` input `in.txt`) depends on
    /// `//pkg:dep|x`, a cache-off dep whose groups `x` and `y` copy two files
    /// from outside the workspace, so the fixpoint's fresh request re-runs it
    /// and sees an edit landing after the write-back. An edit to the
    /// unselected `y` moves no key, so the fixpoint still describes the run:
    /// it is stored, and run 2 hits it, its `@heph/fs` input included (the
    /// transform changed `in.txt`, so only the fixpoint can be hit). An edit
    /// to the selected `x` moves the key: the fixpoint is refused and run 2
    /// executes.
    ///
    /// And through a named group (D13): `fmt` depends on `//pkg:G|lib`, and an
    /// edit after the write-back rewrites `G`. Moving `lib`'s member from
    /// `dep|x` to `dep|y` changes the inputs `fmt` expands, though not its def
    /// hash (which holds `G|lib` as written): the fixpoint is refused. Adding
    /// `dep|y` under another name leaves `lib`'s selection as it ran: the
    /// fixpoint holds.
    #[tokio::test]
    async fn fixpoint_uses_keyed_records() -> anyhow::Result<()> {
        /// Run `//pkg:fmt` twice, editing `edited` (`x` or `y`) after run 1's
        /// write-back; the number of times run 2 executed `fmt`.
        async fn run_2_executions(edited: &str) -> anyhow::Result<usize> {
            let state = tempfile::tempdir()?;
            let (x, y) = (state.path().join("x"), state.path().join("y"));
            std::fs::write(&x, b"x1")?;
            std::fs::write(&y, b"y1")?;
            let dep = pluginstatictarget::Target {
                addr: "//pkg:dep".to_string(),
                driver: "bash".to_string(),
                run: Some(format!(
                    "cat '{}' > x.out && cat '{}' > y.out",
                    x.display(),
                    y.display()
                )),
                out: HashMap::from([
                    ("x".to_string(), vec!["x.out".to_string()]),
                    ("y".to_string(), vec!["y.out".to_string()]),
                ]),
                cache: Some(hcore::htvalue::Value::Bool(false)),
                ..Default::default()
            };
            let fmt = codegen_run_target_with_deps(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                &["//pkg:dep|x"],
            );
            let edit = state.path().join(edited);
            let (engine, root) = engine_with_home_fs_with(vec![dep, fmt], |engine, _| {
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&edit, b"changed").expect("edit the dep's source");
                }));
            })?;
            let pkg_dir = root.path().join("pkg");
            std::fs::create_dir_all(&pkg_dir)?;
            std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

            let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
            let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
            first?;
            assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
            assert_eq!(std::fs::read(pkg_dir.join("in.txt"))?, b"HELLO\n");
            let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
            second?;
            Ok(executions(&ev2, "//pkg:fmt"))
        }

        assert_eq!(
            run_2_executions("y").await?,
            0,
            "an unselected group's change moves no key, so the fixpoint holds"
        );
        assert_eq!(
            run_2_executions("x").await?,
            1,
            "a selected group's change moves the key, so the fixpoint is refused"
        );

        assert_eq!(
            run_2_executions_regrouped(&[("lib", &["//pkg:dep|y"])]).await?,
            1,
            "lib's member selection moved, so the fixpoint is refused"
        );
        assert_eq!(
            run_2_executions_regrouped(&[("lib", &["//pkg:dep|x"]), ("data", &["//pkg:dep|y"])])
                .await?,
            0,
            "lib still selects what ran, so the fixpoint holds"
        );
        Ok(())
    }

    /// Serves `//pkg:G` and nothing else, from a provider the test swaps.
    struct SwappedGroup(SArc<std::sync::Mutex<SArc<pluginstatictarget::Provider>>>);

    impl SwappedGroup {
        /// `G` with `deps` (each name's refs).
        fn group(deps: &[(&str, &[&str])]) -> anyhow::Result<SArc<pluginstatictarget::Provider>> {
            Ok(SArc::new(pluginstatictarget::Provider::new(vec![
                pluginstatictarget::Target {
                    addr: "//pkg:G".to_string(),
                    driver: "group".to_string(),
                    deps: deps
                        .iter()
                        .map(|(name, refs)| {
                            (
                                (*name).to_string(),
                                refs.iter().map(|r| (*r).to_string()).collect(),
                            )
                        })
                        .collect(),
                    ..Default::default()
                },
            ])?))
        }
    }

    impl crate::engine::provider::Provider for SwappedGroup {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "swapped_group".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let current = self
                .0
                .lock()
                .map(|p| SArc::clone(&p))
                .map_err(|e| GetError::Other(anyhow::anyhow!("swapped group: {e}")));
            Box::pin(async move {
                let current = current?;
                crate::engine::provider::Provider::get(&*current, req, ctoken).await
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    /// [`fixpoint_uses_keyed_records`] through `//pkg:G`, named
    /// `{"lib": ["//pkg:dep|x"]}`: `//pkg:fmt` depends on `//pkg:G|lib`, and
    /// after run 1's write-back `G` becomes `after`. The number of times run 2
    /// executed `fmt`.
    async fn run_2_executions_regrouped(after: &[(&str, &[&str])]) -> anyhow::Result<usize> {
        let dep = pluginstatictarget::Target {
            addr: "//pkg:dep".to_string(),
            driver: "bash".to_string(),
            run: Some("echo x > x.out && echo y > y.out".to_string()),
            out: HashMap::from([
                ("x".to_string(), vec!["x.out".to_string()]),
                ("y".to_string(), vec!["y.out".to_string()]),
            ]),
            ..Default::default()
        };
        let fmt = codegen_run_target_with_deps(
            "//pkg:fmt",
            "in_place",
            &["in.txt"],
            "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
            &["//pkg:G|lib"],
        );
        let slot = SArc::new(std::sync::Mutex::new(SwappedGroup::group(&[(
            "lib",
            &["//pkg:dep|x"],
        )])?));
        let after = SwappedGroup::group(after)?;
        let (engine, root) = engine_with_home_fs_with(vec![dep, fmt], |engine, _| {
            let provider = SwappedGroup(SArc::clone(&slot));
            engine
                .register_provider(move |_| Box::new(provider))
                .expect("register the swapped group");
            engine.set_codegen_written_hook(once_after_write_back(move || {
                *slot.lock().expect("swap G") = SArc::clone(&after);
            }));
        })?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("in.txt"))?, b"HELLO\n");
        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        Ok(executions(&ev2, "//pkg:fmt"))
    }

    /// The transform of [`fixpoint_hit`] over every `*.txt` in the package:
    /// uppercase, exactly one trailing newline, idempotent.
    const UPPERCASE_TXT: &str = "for f in *.txt; do \
        printf '%s\\n' \"$(tr a-z A-Z < \"$f\")\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; \
        done";

    /// A hook for [`Engine::set_codegen_written_hook`] that runs `edit` on the
    /// first write-back only: the next run's write-back (a cache hit still
    /// reconciles the tree) must not re-apply the edit under test.
    fn once_after_write_back(
        edit: impl Fn() + Send + Sync + 'static,
    ) -> impl Fn(&Addr) + Send + Sync + 'static {
        on_nth_write_back(1, edit)
    }

    /// A hook that runs `edit` on the `n`th write-back (1-based) and on no
    /// other: for an edit that must land in a later run's window.
    fn on_nth_write_back(
        n: usize,
        edit: impl Fn() + Send + Sync + 'static,
    ) -> impl Fn(&Addr) + Send + Sync + 'static {
        let fired = std::sync::atomic::AtomicUsize::new(0);
        move |_| {
            if fired.fetch_add(1, Ordering::SeqCst) + 1 == n {
                edit();
            }
        }
    }

    /// A file that appears under an in_place target's input glob after the
    /// write-back guard ran and before the fixpoint recompute re-read the tree
    /// is folded into the recomputed key, although the revision stored under
    /// that key never processed it. Stored, every later run would hit it and
    /// never format the new file (#544). So no fixpoint is stored: the next run
    /// executes, and formats it.
    #[tokio::test]
    async fn no_fixpoint_when_an_input_appears_before_the_recompute() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let new = root.join("pkg/new.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&new, b"hello").expect("write new.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");
        assert_eq!(
            std::fs::read(pkg_dir.join("new.txt"))?,
            b"hello",
            "new.txt landed after the write-back, unformatted"
        );

        // The tree now hashes to the key run 1 recomputed. Only a stored
        // fixpoint could make this run a hit.
        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over a file run 1 never processed: {ev2:?}"
        );
        assert_eq!(std::fs::read(pkg_dir.join("new.txt"))?, b"HELLO\n");
        Ok(())
    }

    /// Same window, different edit: a file the write-back left alone (already
    /// formatted, so its bytes were not rewritten) is edited. The recomputed key
    /// covers the edit; the revision under it holds the pre-edit bytes. Stored,
    /// the next run would hit it and its write-back would put those bytes back
    /// over the edit. So no fixpoint is stored: the next run executes, and
    /// formats the edit instead of reverting it.
    #[tokio::test]
    async fn no_fixpoint_when_an_unwritten_input_changes_before_the_recompute() -> anyhow::Result<()>
    {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let b = root.join("pkg/b.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&b, b"changed").expect("edit b.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        // Already at the fixpoint: the write-back finds identical bytes and
        // leaves it alone.
        std::fs::write(pkg_dir.join("b.txt"), b"WORLD\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");
        assert_eq!(
            std::fs::read(pkg_dir.join("b.txt"))?,
            b"changed",
            "the edit landed after the write-back"
        );

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over an edit run 1 never saw: {ev2:?}"
        );
        assert_eq!(
            std::fs::read(pkg_dir.join("b.txt"))?,
            b"CHANGED\n",
            "the edit must be formatted, not reverted to the revision's bytes"
        );
        Ok(())
    }

    /// The converse: a file the write-back *created* is not an edit from
    /// outside. The revision holds it, so the recomputed key describes the
    /// revision and the fixpoint is stored — the next run is a hit.
    #[tokio::test]
    async fn fixpoint_covers_a_file_the_write_back_created() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:fmt",
            "in_place",
            &["*.txt"],
            &format!("{UPPERCASE_TXT} && printf 'GEN\\n' > gen.txt"),
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");
        assert_eq!(std::fs::read(pkg_dir.join("gen.txt"))?, b"GEN\n");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            0,
            "a file the write-back created must not cost the fixpoint: {ev2:?}"
        );
        Ok(())
    }

    /// A path the write-back wrote is excused from the before/after comparison
    /// only for the bytes the write-back put there. Edited after the write
    /// (`HELLO\n` → `edited`) and before the recompute, its new bytes reach the
    /// recomputed key while the revision holds `HELLO\n`. Stored, the next run
    /// would hit it and its write-back would revert the edit. So no fixpoint is
    /// stored: the next run executes, and formats the edit.
    #[tokio::test]
    async fn no_fixpoint_when_a_written_file_is_edited_before_the_recompute() -> anyhow::Result<()>
    {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let a = root.join("pkg/a.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&a, b"edited").expect("edit a.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(
            std::fs::read(pkg_dir.join("a.txt"))?,
            b"edited",
            "the edit landed after the write-back"
        );

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over an edit to a written file: {ev2:?}"
        );
        assert_eq!(
            std::fs::read(pkg_dir.join("a.txt"))?,
            b"EDITED\n",
            "the edit must be formatted, not reverted to the revision's bytes"
        );
        Ok(())
    }

    /// [`no_fixpoint_when_a_written_file_is_edited_before_the_recompute`] for a
    /// file the write-back created rather than rewrote: being new to the tree
    /// excuses its appearance, not whatever bytes it holds by the recompute.
    #[tokio::test]
    async fn no_fixpoint_when_a_created_file_is_edited_before_the_recompute() -> anyhow::Result<()>
    {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                &format!("{UPPERCASE_TXT} && printf 'GEN\\n' > gen.txt"),
            )],
            |engine, root| {
                let generated = root.join("pkg/gen.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&generated, b"other").expect("edit gen.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("gen.txt"))?, b"other");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over an edit to a created file: {ev2:?}"
        );
        assert_eq!(std::fs::read(pkg_dir.join("gen.txt"))?, b"GEN\n");
        Ok(())
    }

    /// An input file the run read and the write-back left alone is removed
    /// before the recompute. The recomputed key covers a tree without it; the
    /// revision holds it. Stored, the next run would hit and its write-back
    /// would bring the removed file back. So no fixpoint is stored.
    #[tokio::test]
    async fn no_fixpoint_when_an_input_is_removed_before_the_recompute() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let b = root.join("pkg/b.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::remove_file(&b).expect("remove b.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("b.txt"), b"WORLD\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert!(!pkg_dir.join("b.txt").exists(), "the removal landed");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over a tree without b.txt: {ev2:?}"
        );
        assert!(
            !pkg_dir.join("b.txt").exists(),
            "the removed file must stay removed, not be restored from the revision"
        );
        Ok(())
    }

    /// The `@heph/fs:file` form of the fixpoint: literal output paths become
    /// one `file()` input each instead of a glob, and the written path is
    /// still recognised — the next run is a hit.
    #[tokio::test]
    async fn fixpoint_hit_over_file_inputs() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:fmt",
            "in_place",
            &["a.txt", "b.txt"],
            UPPERCASE_TXT,
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("b.txt"), b"WORLD\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            0,
            "the fixpoint over file() inputs must be stored: {ev2:?}"
        );
        Ok(())
    }

    /// [`no_fixpoint_when_an_unwritten_input_changes_before_the_recompute`]
    /// over `file()` inputs: the already-formatted `b.txt` is edited in the
    /// window, so no fixpoint is stored and the next run formats the edit.
    #[tokio::test]
    async fn no_fixpoint_when_an_unwritten_file_input_changes_before_the_recompute()
    -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["a.txt", "b.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let b = root.join("pkg/b.txt");
                engine.set_codegen_written_hook(once_after_write_back(move || {
                    std::fs::write(&b, b"changed").expect("edit b.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("b.txt"), b"WORLD\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("b.txt"))?, b"changed");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            1,
            "run 2 hit a fixpoint keyed over an edit run 1 never saw: {ev2:?}"
        );
        assert_eq!(std::fs::read(pkg_dir.join("b.txt"))?, b"CHANGED\n");
        Ok(())
    }

    /// The write-back on a cache hit stores a fixpoint too, and is held to the
    /// same check. Run 1 formats `a.txt` and stores its fixpoint; `a.txt` is
    /// put back, so run 2 hits the primary key and writes `HELLO\n` back; an
    /// edit to the unwritten `b.txt` lands in that second write-back's window.
    /// Run 3 must execute rather than hit a key covering the edit.
    #[tokio::test]
    async fn no_fixpoint_from_a_cache_hit_write_back_when_an_input_changes() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs_with(
            vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["*.txt"],
                UPPERCASE_TXT,
            )],
            |engine, root| {
                let b = root.join("pkg/b.txt");
                engine.set_codegen_written_hook(on_nth_write_back(2, move || {
                    std::fs::write(&b, b"changed").expect("edit b.txt");
                }));
            },
        )?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        std::fs::write(pkg_dir.join("b.txt"), b"WORLD\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first?;
        assert_eq!(executions(&ev1, "//pkg:fmt"), 1, "{ev1:?}");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");

        // Back to the tree run 1 read: the primary key.
        std::fs::write(pkg_dir.join("a.txt"), b"hello")?;
        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second?;
        assert_eq!(
            executions(&ev2, "//pkg:fmt"),
            0,
            "run 2 must hit the primary key and write back from the cache: {ev2:?}"
        );
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"HELLO\n");
        assert_eq!(std::fs::read(pkg_dir.join("b.txt"))?, b"changed");

        let (third, ev3) = resolve_collecting_events(&engine, &addr).await;
        third?;
        assert_eq!(
            executions(&ev3, "//pkg:fmt"),
            1,
            "run 3 hit a fixpoint the cache-hit write-back keyed over an edit: {ev3:?}"
        );
        assert_eq!(std::fs::read(pkg_dir.join("b.txt"))?, b"CHANGED\n");
        Ok(())
    }

    /// The in_place write-back guard must survive an uncacheable (non-fs)
    /// dependency in the target's meta chain.
    ///
    /// The guard re-hashes the target on a fresh hash-only request. #193
    /// forbade hash-only requests from taking the result lock and answered
    /// `HashUnknownError` for EVERY non-fs target that would need it — but
    /// the self-deadlock it closed requires the outer request to be riding a
    /// read guard on the addr, and uncacheable resolutions hand out no guard
    /// at all (`LockedResolution { guard: None }`). The blanket raise made
    /// the guard structurally unable to verify any in_place target whose
    /// meta chain crosses a cache-off dep — `heph r lint //...` over
    /// toolchains reached through `//@heph/bin:*` (hostbin is cache-off)
    /// failed on every already-linted target.
    #[tokio::test]
    async fn in_place_write_back_survives_an_uncacheable_dep() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            // A cache-off, non-fs dependency — the hostbin shape.
            pluginstatictarget::Target {
                addr: "//pkg:tool".to_string(),
                driver: "bash".to_string(),
                run: Some("true".to_string()),
                out: HashMap::new(),
                codegen: None,
                deps: HashMap::new(),
                labels: vec![],
                cache: Some(hcore::htvalue::Value::Bool(false)),
                ..Default::default()
            },
            codegen_run_target_with_deps(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                "printf '%s\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                &["//pkg:tool"],
            ),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

        let fmt = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (res, _ev) = resolve_collecting_events(&engine, &fmt).await;
        res.with_context(
            || "the write-back guard must be able to re-hash across an uncacheable dep",
        )?;
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "the in_place transform must have been written back"
        );

        // Second run: already-transformed tree — the cached-hit path runs the
        // same guard (this is the `r lint //...` on an already-linted repo).
        let (res, _ev) = resolve_collecting_events(&engine, &fmt).await;
        res.with_context(|| "the guard must also pass on the cached re-run")?;
        Ok(())
    }

    /// An `in_place` codegen target reached only as a DEPENDENCY still writes its
    /// tree back. What a codegen target says the tree should hold does not depend
    /// on whether the user named it or reached it through something else — the
    /// same rule `copy` follows (see [`copy_dep_is_written_back_and_stamped`]).
    ///
    /// This used to assert the opposite, gated on `is_top`. The gate was never
    /// justified in its commit, and it made tree state depend on how the run was
    /// phrased: `heph run //pkg:fmt` formatted, `heph run //pkg:consumer` (which
    /// depends on fmt) did not.
    #[tokio::test]
    async fn in_place_dep_is_written_back() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
            ),
            // A consumer that depends on the in_place target but is itself a
            // plain (non-codegen) target. Uses the `bash` driver registered by
            // engine_with_home_fs.
            pluginstatictarget::Target {
                addr: "//pkg:consumer".to_string(),
                driver: "bash".to_string(),
                run: Some("true".to_string()),
                out: HashMap::new(),
                codegen: None,
                deps: HashMap::from([("".to_string(), vec!["//pkg:fmt".to_string()])]),
                labels: vec![],
                ..Default::default()
            },
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

        // Resolve the consumer (top-level). fmt is pulled in only as a dep, and
        // its transform must still land on the tree.
        let consumer = hmodel::htaddr::parse_addr("//pkg:consumer")?;
        let (res, _ev) = resolve_collecting_events(&engine, &consumer).await;
        res.expect("consumer must resolve");
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "an in_place target reached as a dependency must write its tree back"
        );

        // And requesting fmt directly is now a no-op on an already-transformed
        // tree — the fixpoint the dep frame registered, not a re-execution.
        let fmt = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let (res, _ev) = resolve_collecting_events(&engine, &fmt).await;
        res.expect("fmt must resolve");
        assert_eq!(
            std::fs::read(pkg_dir.join("in.txt"))?,
            b"HELLO\n",
            "a directly-requested in_place target must leave the transformed tree alone"
        );
        Ok(())
    }

    /// A plain (non-codegen) consumer of a `copy` codegen target. The generated
    /// file is the copy target's wherever the run reached it from, so building the
    /// consumer must land it in the tree — stamped — even though the copy target
    /// is only a dependency. The mirror image of
    /// [`in_place_dep_is_not_written_back`], which pins the opposite rule for the
    /// mode that rewrites tracked sources.
    fn copy_target_with_consumer() -> Vec<pluginstatictarget::Target> {
        vec![
            codegen_run_target("//pkg:cp", "copy", &["*.gen"], "echo generated > out.gen"),
            pluginstatictarget::Target {
                addr: "//pkg:consumer".to_string(),
                driver: "bash".to_string(),
                run: Some("true".to_string()),
                out: HashMap::new(),
                codegen: None,
                deps: HashMap::from([("".to_string(), vec!["//pkg:cp".to_string()])]),
                labels: vec![],
                ..Default::default()
            },
        ]
    }

    #[tokio::test]
    async fn copy_dep_is_written_back_and_stamped() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(copy_target_with_consumer())?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;

        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        // Only the consumer is requested; //pkg:cp is reached as a dependency.
        let consumer = hmodel::htaddr::parse_addr("//pkg:consumer")?;
        let (res, _ev) = resolve_collecting_events(&engine, &consumer).await;
        res.expect("consumer must resolve");

        let gen_file = pkg_dir.join("out.gen");
        assert_eq!(
            std::fs::read(&gen_file).ok().as_deref(),
            Some(b"generated\n".as_slice()),
            "a copy target reached as a dependency must still write its output to the tree"
        );
        if xattr_supported {
            assert!(
                xattr::get(&gen_file, hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "a dep-reached copy output must carry the codegen xattr"
            );
        }
        Ok(())
    }

    /// The other way a copy target loses `is_top`: inlined as a transparent group
    /// member. `heph run //pkg:all` resolves the member with the group as its
    /// parent, so the member's own frame is not top-level — and its generated file
    /// must land all the same.
    #[tokio::test]
    async fn copy_group_member_is_written_back_and_stamped() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            codegen_run_target("//pkg:cp", "copy", &["*.gen"], "echo generated > out.gen"),
            pluginstatictarget::Target {
                addr: "//pkg:all".to_string(),
                driver: "group".to_string(),
                raw_config: HashMap::from([(
                    "deps".to_string(),
                    hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                        "//pkg:cp".to_string(),
                    )]),
                )]),
                ..Default::default()
            },
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;

        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        let group = hmodel::htaddr::parse_addr("//pkg:all")?;
        let (res, _ev) = resolve_collecting_events(&engine, &group).await;
        res.expect("group must resolve");

        let gen_file = pkg_dir.join("out.gen");
        assert_eq!(
            std::fs::read(&gen_file).ok().as_deref(),
            Some(b"generated\n".as_slice()),
            "a copy target inlined as a group member must still write its output to the tree"
        );
        if xattr_supported {
            assert!(
                xattr::get(&gen_file, hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "a group-member copy output must carry the codegen xattr"
            );
        }
        Ok(())
    }

    /// The reported bug, in its dependency form: the copy target's output path
    /// already holds an unstamped file (checked in, or generated before the target
    /// owned it) and the bytes match, so there is nothing to write — only
    /// provenance to record. It must be recorded anyway, or the file stays visible
    /// to every glob that walks the package.
    #[tokio::test]
    async fn copy_dep_stamps_a_preexisting_unstamped_file() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(copy_target_with_consumer())?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("out.gen"), b"generated\n")?;

        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        let consumer = hmodel::htaddr::parse_addr("//pkg:consumer")?;
        let (res, _ev) = resolve_collecting_events(&engine, &consumer).await;
        res.expect("consumer must resolve");

        if xattr_supported {
            assert!(
                xattr::get(pkg_dir.join("out.gen"), hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "a dep-reached copy target must claim a pre-existing tree file it owns"
            );
        }
        Ok(())
    }

    /// `--frozen` follows the write-back: it reports a codegen divergence reached
    /// through a *dependency*, and still writes nothing.
    ///
    /// This is what keeps `--frozen` meaning "this run would not touch the tree".
    /// Once a dep frame materializes, a frozen check that only looked at top-level
    /// frames would pass while the real run rewrote the tree underneath it — a CI
    /// gate that reports clean on a dirty tree.
    ///
    /// `--frozen` reaches those frames through the request (they resolve with
    /// `ResultOptions::default()`), which is why the flag is request-scoped rather
    /// than per-call.
    #[tokio::test]
    async fn frozen_run_reports_a_dep_codegen_divergence_and_writes_nothing() -> anyhow::Result<()>
    {
        let (engine, root) = engine_with_home_fs(copy_target_with_consumer())?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;

        let rs = engine.new_state();
        let consumer = hmodel::htaddr::parse_addr("//pkg:consumer")?;
        let res = engine
            .clone()
            .result_addr(
                rs,
                &consumer,
                OutputMatcher::All,
                &ResultOptions {
                    frozen: true,
                    ..Default::default()
                },
            )
            .await;
        let err = match res {
            Ok(_) => {
                panic!("a frozen run must fail when a dep's codegen output is not in the tree")
            }
            Err(e) => e,
        };
        // Asserted on the rendered chain, not by downcast: the error crossed a
        // dependency boundary, so `classify_failure` has already wrapped it as a
        // recorded target failure and `downcast_chain_ref` (which walks only the
        // memoizer's `SharedAnyhow` links) no longer reaches the typed error. The
        // sentence is what the user sees either way.
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("frozen check failed: //pkg:cp"),
            "frozen failure must name the diverging codegen target, got: {rendered}"
        );

        assert!(
            !pkg_dir.join("out.gen").exists(),
            "a frozen run must not write a dependency's copy output into the tree"
        );
        Ok(())
    }

    /// Multi-file in_place: a glob output covering several files transforms each
    /// of them, and a re-run over the transformed tree is a no-op cache hit —
    /// exercising the per-file write-back walk and the multi-file fixpoint.
    #[tokio::test]
    async fn fixpoint_hit_multi_file() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:fmt",
            "in_place",
            &["*.txt"],
            // cwd = ws/pkg. Normalize every .txt file in place.
            "for f in *.txt; do printf '%s\\n' \"$(tr a-z A-Z < \"$f\")\" > \"$f.t\" && mv \"$f.t\" \"$f\"; done",
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"aaa")?;
        std::fs::write(pkg_dir.join("b.txt"), b"bbb")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let fmt = addr.format();
        let fmt_executed = |evs: &[BuildEvent]| {
            evs.iter().any(
                |e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr, .. } if *addr == fmt),
            )
        };

        let (first, ev1) = resolve_collecting_events(&engine, &addr).await;
        first.expect("first resolve must succeed");
        assert!(fmt_executed(&ev1), "first run must execute");
        assert_eq!(std::fs::read(pkg_dir.join("a.txt"))?, b"AAA\n");
        assert_eq!(std::fs::read(pkg_dir.join("b.txt"))?, b"BBB\n");

        let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
        second.expect("second resolve must succeed");
        assert!(
            !fmt_executed(&ev2),
            "second run over the transformed multi-file tree must be a cache hit, got {ev2:?}"
        );
        Ok(())
    }

    /// `has_codegen_output` is any non-`None` path; `has_in_place_output` only
    /// an `in_place` one, wherever it sits among the outputs.
    #[test]
    fn codegen_output_predicates_over_each_mode() {
        use crate::engine::driver::targetdef::Output;
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};

        let output = |modes: Vec<CodegenMode>| Output {
            group: "g".to_string(),
            paths: modes
                .into_iter()
                .map(|codegen_tree| Path {
                    content: Content::FilePath("pkg/f".into()),
                    codegen_tree,
                    collect: false,
                })
                .collect(),
        };
        let in_place = || CodegenMode::InPlace {
            write_on_failure: false,
        };
        let cases = [
            ("no outputs", vec![], (false, false)),
            (
                "none",
                vec![output(vec![CodegenMode::None])],
                (false, false),
            ),
            ("copy", vec![output(vec![CodegenMode::Copy])], (true, false)),
            ("in_place", vec![output(vec![in_place()])], (true, true)),
            (
                "in_place after a plain path",
                vec![output(vec![CodegenMode::None, in_place()])],
                (true, true),
            ),
            (
                "in_place in a later group",
                vec![
                    output(vec![CodegenMode::Copy]),
                    output(vec![CodegenMode::None]),
                    output(vec![in_place()]),
                ],
                (true, true),
            ),
        ];
        for (name, outputs, want) in cases {
            assert_eq!(
                (has_codegen_output(&outputs), has_in_place_output(&outputs)),
                want,
                "{name}"
            );
        }
    }

    /// The in-place guard watches the hashed inputs that read an `in_place`
    /// output's own addr. An unhashed input, another path, a glob that is not
    /// the output's glob, and a `copy` output do not pair.
    #[test]
    fn in_place_pairing_by_addr() {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};
        use crate::engine::driver::targetdef::{Input, InputMode, Output};
        use hbuiltins::pluginfs::{file_addr, glob_addr};

        let path = |content, codegen_tree| Path {
            content,
            codegen_tree,
            collect: false,
        };
        let outputs = vec![Output {
            group: "main".to_string(),
            paths: vec![
                path(
                    Content::FilePath("pkg/a.go".into()),
                    CodegenMode::InPlace {
                        write_on_failure: true,
                    },
                ),
                path(
                    Content::Glob("pkg/*.txt".into()),
                    CodegenMode::InPlace {
                        write_on_failure: true,
                    },
                ),
                // Not in_place: never guarded.
                path(Content::FilePath("pkg/c.go".into()), CodegenMode::Copy),
            ],
        }];
        let input = |addr: Addr, hashed| Input {
            dep_name: String::new(),
            r#ref: crate::engine::driver::TargetAddr {
                r#ref: addr,
                output: None,
                filters: vec![],
            },
            mode: InputMode::Standard,
            origin_id: "o".to_string(),
            annotations: BTreeMap::new(),
            hashed,
            runtime: true,
            origin: crate::engine::driver::targetdef::InputOrigin::Unspecified,
        };
        let inputs = vec![
            input(file_addr("pkg/a.go"), true),
            input(file_addr("pkg/a.go"), false),
            input(file_addr("pkg/b.go"), true),
            input(glob_addr("pkg/*.txt", &[]), true),
            input(glob_addr("pkg/*.txt", &["pkg/x.txt"]), true),
            input(file_addr("pkg/c.go"), true),
        ];

        let watched: Vec<String> = in_place_watched_inputs(&outputs, &inputs)
            .expect("every output has an fs spelling")
            .iter()
            .map(Addr::format)
            .collect();
        assert_eq!(
            watched,
            vec![
                file_addr("pkg/a.go").format(),
                glob_addr("pkg/*.txt", &[]).format(),
            ],
        );
    }

    /// An in_place glob output in package `app/[slug]` (escaped, in the
    /// output dialect) pairs with the fs glob that reads that package: the
    /// two dialects spell the package differently, and the guard compares
    /// addrs.
    #[test]
    fn in_place_pairing_in_a_metachar_package() {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};
        use crate::engine::driver::targetdef::{Input, InputMode, Output};
        use hbuiltins::pluginfs::glob_addr;

        let outputs = vec![Output {
            group: "main".to_string(),
            paths: vec![Path {
                content: Content::Glob("app/[[]slug[]]/*.txt".into()),
                codegen_tree: CodegenMode::InPlace {
                    write_on_failure: true,
                },
                collect: true,
            }],
        }];
        let read = glob_addr(r"app/\[slug\]/*.txt", &[]);
        let inputs = vec![Input {
            dep_name: String::new(),
            r#ref: crate::engine::driver::TargetAddr {
                r#ref: read.clone(),
                output: None,
                filters: vec![],
            },
            mode: InputMode::Standard,
            origin_id: "o".to_string(),
            annotations: BTreeMap::new(),
            hashed: true,
            runtime: true,
            origin: crate::engine::driver::targetdef::InputOrigin::Unspecified,
        }];
        assert_eq!(
            in_place_watched_inputs(&outputs, &inputs).expect("translatable"),
            vec![read]
        );

        // An output glob with no fs glob spelling fails the guard rather than
        // watch an addr that reads something else.
        let untranslatable = vec![Output {
            group: "main".to_string(),
            paths: vec![Path {
                content: Content::Glob(r"app/[a\]b]/*.txt".into()),
                codegen_tree: CodegenMode::InPlace {
                    write_on_failure: true,
                },
                collect: true,
            }],
        }];
        let err = in_place_watched_inputs(&untranslatable, &inputs)
            .expect_err("a `\\` in a class has no wax spelling");
        assert!(
            format!("{err:#}").contains("no fs glob (wax) spelling"),
            "{err:#}"
        );
    }

    /// `CopyOutputs` matches a glob in the collector's dialect: an escaped
    /// package is literal, and `*` stays inside one component.
    #[test]
    fn copy_outputs_match_a_metachar_package_glob() -> anyhow::Result<()> {
        use crate::engine::driver::targetdef::Output;
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};

        let def = TargetDef {
            outputs: vec![Output {
                group: "gen".to_string(),
                paths: vec![Path {
                    content: Content::Glob("app/[[]slug[]]/*.gen.txt".into()),
                    codegen_tree: CodegenMode::Copy,
                    collect: true,
                }],
            }],
            ..Default::default()
        };
        let outs = CopyOutputs::of(&def)?;
        assert_eq!(outs.output_of(b"app/[slug]/page.gen.txt"), Some("gen"));
        assert_eq!(outs.output_of(b"app/s/page.gen.txt"), None);
        assert_eq!(outs.output_of(b"app/[slug]/sub/page.gen.txt"), None);
        Ok(())
    }

    /// A glob's root is its literal prefix *unescaped*: the write-back may
    /// remove a directory emptied below `app/[slug]/gen`, never the package
    /// directory itself nor anything outside it.
    #[test]
    fn copy_outputs_below_root_of_a_metachar_package_glob() -> anyhow::Result<()> {
        use crate::engine::driver::targetdef::Output;
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};

        let def = TargetDef {
            outputs: vec![Output {
                group: "gen".to_string(),
                paths: vec![Path {
                    content: Content::Glob("app/[[]slug[]]/gen/**/*.txt".into()),
                    codegen_tree: CodegenMode::Copy,
                    collect: true,
                }],
            }],
            ..Default::default()
        };
        let outs = CopyOutputs::of(&def)?;
        assert!(outs.below_root(b"app/[slug]/gen/sub/"));
        assert!(!outs.below_root(b"app/[slug]/gen"));
        assert!(!outs.below_root(b"app/[slug]/"));
        assert!(!outs.below_root(b"app/s/gen/sub/"));
        Ok(())
    }

    /// End-to-end provenance: after a `copy` codegen target writes a net-new
    /// file, which its write-back records in the codegen index, a subsequent
    /// `@heph/fs` glob over the same tree EXCLUDES it (so it is never
    /// double-sourced), while an in_place output, never recorded, stays visible
    /// to a glob.
    #[tokio::test]
    async fn recorded_copy_output_excluded_from_later_glob() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            codegen_run_target("//pkg:cp", "copy", &["*.gen"], "echo generated > out.gen"),
            codegen_run_target("//pkg:ip", "in_place", &["keep.txt"], "true"),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("keep.txt"), b"keep\n")?;

        // Materialize + record the copy output, and write back the in_place file.
        resolve_collecting_events(&engine, &hmodel::htaddr::parse_addr("//pkg:cp")?)
            .await
            .0
            .expect("copy target resolves");
        resolve_collecting_events(&engine, &hmodel::htaddr::parse_addr("//pkg:ip")?)
            .await
            .0
            .expect("in_place target resolves");

        // A glob over the recorded copy output must yield nothing, and say so
        // on the request's event stream.
        let gen_glob = hbuiltins::pluginfs::glob_addr("pkg/*.gen", &[]);
        let (res, events) = resolve_collecting_events(&engine, &gen_glob).await;
        let gen_res = res.expect("glob over generated files resolves");
        // A glob over the in_place output must still see it.
        let keep_glob = hbuiltins::pluginfs::glob_addr("pkg/keep.txt", &[]);
        let (res, _) = resolve_collecting_events(&engine, &keep_glob).await;
        let keep_res = res.expect("glob over in_place output resolves");

        assert!(
            gen_res.artifacts.is_empty(),
            "recorded copy output must be excluded from a later glob, got {} artifacts",
            gen_res.artifacts.len(),
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.kind,
                BuildEventKind::CodegenExcluded { path, addr: Some(addr), .. }
                    if path == "pkg/out.gen" && addr == "//pkg:cp"
            )),
            "the exclusion reaches the request as CodegenExcluded, got {events:?}"
        );
        assert!(
            !keep_res.artifacts.is_empty(),
            "in_place output must remain visible to a glob",
        );
        Ok(())
    }

    /// A net-new `copy` codegen target: after resolve the generated file is
    /// materialized into the workspace root AND carries the codegen xattr (so a
    /// later fs glob excludes it). An in_place target's re-emitted file exists
    /// but is NOT stamped.
    #[tokio::test]
    async fn writeback_xattr() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            // Copy: generates a net-new file. The introspect input is a glob
            // (`pkg/*.gen`) so the not-yet-existing output doesn't error at
            // input resolution the way a `file()` over a missing path would.
            codegen_run_target("//pkg:cp", "copy", &["*.gen"], "echo generated > out.gen"),
            // In-place: re-emits an existing tracked source file untouched.
            codegen_run_target("//pkg:ip", "in_place", &["src.txt"], "true"),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("src.txt"), b"src\n")?;

        // Probe whether this filesystem actually persists xattrs; skip the
        // assertions (not the run) if not, so a tmpfs can't make us flake.
        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        let cp_addr = hmodel::htaddr::parse_addr("//pkg:cp")?;
        let ip_addr = hmodel::htaddr::parse_addr("//pkg:ip")?;

        let (res, _e) = resolve_collecting_events(&engine, &cp_addr).await;
        res.expect("copy codegen target must resolve");
        let (res, _e) = resolve_collecting_events(&engine, &ip_addr).await;
        res.expect("in_place codegen target must resolve");

        let gen_file = root.path().join("pkg/out.gen");
        assert!(
            gen_file.exists(),
            "copy codegen file must be written to the tree"
        );
        let src_file = root.path().join("pkg/src.txt");
        assert!(
            src_file.exists(),
            "in_place codegen file must exist in the tree"
        );

        if xattr_supported {
            assert!(
                xattr::get(&gen_file, hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "net-new copy output must carry the codegen xattr"
            );
            assert!(
                xattr::get(&src_file, hbuiltins::pluginfs::CODEGEN_XATTR)?.is_none(),
                "in_place output must NOT carry the codegen xattr"
            );
        }
        Ok(())
    }

    /// A `copy` codegen target whose output path already exists in the tree
    /// unstamped (checked in, or generated before the target owned it) must take
    /// ownership of it: the write-back stamps the provenance xattr even when the
    /// bytes on disk already match, so a later fs glob stops double-sourcing it.
    #[tokio::test]
    async fn writeback_stamps_a_preexisting_unstamped_file() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:cp",
            "copy",
            &["*.gen"],
            "echo generated > out.gen",
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        // Pre-existing and unstamped, with exactly the bytes the target emits —
        // the write-back has nothing to write, only provenance to record.
        std::fs::write(pkg_dir.join("out.gen"), b"generated\n")?;

        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        resolve_collecting_events(&engine, &hmodel::htaddr::parse_addr("//pkg:cp")?)
            .await
            .0
            .expect("copy target resolves");

        if xattr_supported {
            assert!(
                xattr::get(pkg_dir.join("out.gen"), hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "a copy target must stamp a pre-existing tree file it now owns"
            );
        }
        Ok(())
    }

    /// An `in_place` target must NOT write back into a tree file that another
    /// `copy` codegen target owns (stamped with the codegen xattr). Here `//pkg:cp`
    /// generates+stamps `out.gen`; `//pkg:ip` (in_place) then regenerates `out.gen`
    /// with different bytes. The guard leaves the copy-owned file untouched.
    #[tokio::test]
    async fn in_place_does_not_clobber_copy_controlled_file() -> anyhow::Result<()> {
        let (engine, root) = engine_with_home_fs(vec![
            codegen_run_target("//pkg:cp", "copy", &["*.gen"], "echo copyowned > out.gen"),
            // in_place over the same path, emitting DIFFERENT bytes.
            codegen_run_target(
                "//pkg:ip",
                "in_place",
                &["*.gen"],
                "echo clobbered > out.gen",
            ),
        ])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;

        // Skip the guard assertion (not the run) on a filesystem without xattrs —
        // without a stamp there is nothing to protect and no way to detect one.
        let probe = root.path().join(".xattr_probe");
        std::fs::write(&probe, b"x")?;
        let xattr_supported = xattr::set(&probe, hbuiltins::pluginfs::CODEGEN_XATTR, b"v").is_ok();

        // Copy first: writes+stamps out.gen. Then in_place tries to overwrite it.
        resolve_collecting_events(&engine, &hmodel::htaddr::parse_addr("//pkg:cp")?)
            .await
            .0
            .expect("copy target resolves");
        resolve_collecting_events(&engine, &hmodel::htaddr::parse_addr("//pkg:ip")?)
            .await
            .0
            .expect("in_place target resolves");

        let gen_file = pkg_dir.join("out.gen");
        if xattr_supported {
            assert_eq!(
                std::fs::read(&gen_file)?,
                b"copyowned\n",
                "in_place must not clobber a copy-controlled tree file",
            );
            assert!(
                xattr::get(&gen_file, hbuiltins::pluginfs::CODEGEN_XATTR)?.is_some(),
                "the copy target's provenance stamp must survive",
            );
        }
        Ok(())
    }

    /// `--frozen` on an in_place fmt target: when the tree does not yet match the
    /// generated output, the check fails with a typed `FrozenCheckError` and
    /// nothing is written; once the tree matches, it succeeds.
    #[tokio::test]
    async fn frozen_fails_on_dirty() -> anyhow::Result<()> {
        // The run script normalizes the input (uppercases) in place, so the
        // generated output differs from a lowercase tree file but matches an
        // already-uppercase one. Each scenario uses its OWN engine/root and runs
        // the target exactly once — avoiding the sandbox reuse that a second
        // execute on the same no-args addr would trigger.
        let run = "tr a-z A-Z < in.txt > in.txt.tmp && mv in.txt.tmp in.txt";
        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        let frozen_opts = ResultOptions {
            frozen: true,
            ..Default::default()
        };

        let seed_engine = |seed: &'static [u8]| {
            let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                run,
            )])?;
            let pkg_dir = root.path().join("pkg");
            std::fs::create_dir_all(&pkg_dir)?;
            std::fs::write(pkg_dir.join("in.txt"), seed)?;
            anyhow::Ok((engine, root))
        };

        // Dirty tree (lowercase): frozen must fail with a typed FrozenCheckError
        // and write nothing.
        let (engine, root) = seed_engine(b"hello\n")?;
        let tree_file = root.path().join("pkg/in.txt");
        let rs = engine.new_state();
        let err = engine
            .clone()
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &frozen_opts)
            .await
            .err()
            .expect("frozen check on a dirty tree must error");
        drop(rs);
        // The top-level frame surfaces the recorded `TargetFailure` whose
        // record carries the original `FrozenCheckError`'s diff.
        let tf = err
            .downcast_ref::<TargetFailure>()
            .expect("top-level error must be a recorded TargetFailure");
        assert!(
            tf.record.frozen_diff.is_some(),
            "frozen failure must carry a FrozenCheckError, got: {:?}",
            tf.record
        );
        assert_eq!(
            std::fs::read(&tree_file)?,
            b"hello\n",
            "frozen mode must not modify the tree"
        );

        // Clean tree (already uppercase): frozen must pass.
        let (engine, _root) = seed_engine(b"HELLO\n")?;
        let rs = engine.new_state();
        engine
            .clone()
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &frozen_opts)
            .await
            .expect("frozen check on a clean tree must succeed");
        Ok(())
    }

    /// `--frozen` must also catch an exec-bit-only divergence: the on-disk bytes
    /// match the generated output but the exec bit differs. Since `@heph/fs` now
    /// hashes (content + exec-bit), this is real drift a non-frozen run would
    /// write back, so frozen must fail rather than report the tree clean.
    #[cfg(unix)]
    #[tokio::test]
    async fn frozen_fails_on_exec_bit_drift() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let addr = hmodel::htaddr::parse_addr("//pkg:mkexec")?;
        let frozen_opts = ResultOptions {
            frozen: true,
            ..Default::default()
        };
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:mkexec",
            "in_place",
            &["*.sh"],
            // Identical bytes to the seed, but executable in the sandbox.
            "printf 'echo hi\\n' > run.sh && chmod +x run.sh",
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        let script = pkg_dir.join("run.sh");
        std::fs::write(&script, b"echo hi\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))?;

        let rs = engine.new_state();
        let err = engine
            .clone()
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &frozen_opts)
            .await
            .err()
            .expect("frozen check must fail on exec-bit-only drift");
        drop(rs);
        let tf = err
            .downcast_ref::<TargetFailure>()
            .expect("top-level error must be a recorded TargetFailure");
        assert!(
            tf.record.frozen_diff.is_some(),
            "frozen failure must carry a FrozenCheckError, got: {:?}",
            tf.record
        );
        // Frozen never writes: the tree file stays non-executable.
        let mode = std::fs::metadata(&script)?.permissions().mode();
        assert!(
            mode & 0o111 == 0,
            "frozen mode must not chmod the tree (mode {mode:o})"
        );
        Ok(())
    }

    /// Mirror of `write_back_applies_exec_bit_on_unchanged_content` for the strip
    /// direction: an in_place target that emits a NON-executable file over a
    /// byte-identical executable tree file must clear the exec bit on write-back
    /// (x=false is part of the hash identity just as x=true is).
    #[cfg(unix)]
    #[tokio::test]
    async fn write_back_strips_exec_bit_on_unchanged_content() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
            "//pkg:rmexec",
            "in_place",
            &["*.sh"],
            // Identical bytes, but explicitly non-executable in the sandbox.
            "printf 'echo hi\\n' > run.sh && chmod -x run.sh",
        )])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        let script = pkg_dir.join("run.sh");
        std::fs::write(&script, b"echo hi\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let addr = hmodel::htaddr::parse_addr("//pkg:rmexec")?;
        let (res, _events) = resolve_collecting_events(&engine, &addr).await;
        res.expect("rmexec target resolves");

        let mode = std::fs::metadata(&script)?.permissions().mode();
        assert!(
            mode & 0o111 == 0,
            "write-back must strip the exec bit even when content is unchanged (mode {mode:o})",
        );
        Ok(())
    }

    /// A codegen target with MULTIPLE output groups must write back EVERY group's
    /// artifact. The write-back loop is driven off the cached artifacts (looking
    /// up each group's mode), so it covers all of them — not just the first one
    /// found for a group.
    #[tokio::test]
    async fn multi_group_codegen_writes_all_groups() -> anyhow::Result<()> {
        let target = pluginstatictarget::Target {
            addr: "//pkg:fmt".to_string(),
            driver: "bash".to_string(),
            run: Some(
                "tr a-z A-Z < a.txt > a.t && mv a.t a.txt; \
                 tr a-z A-Z < b.txt > b.t && mv b.t b.txt"
                    .to_string(),
            ),
            out: HashMap::from([
                ("ga".to_string(), vec!["a.txt".to_string()]),
                ("gb".to_string(), vec!["b.txt".to_string()]),
            ]),
            codegen: Some("in_place".to_string()),
            deps: HashMap::from([(
                "".to_string(),
                vec!["//@heph/introspect:outputs".to_string()],
            )]),
            labels: vec![],
            ..Default::default()
        };
        let (engine, root) = engine_with_home_fs(vec![target])?;
        let pkg_dir = root.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("a.txt"), b"aaa\n")?;
        std::fs::write(pkg_dir.join("b.txt"), b"bbb\n")?;

        let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
        resolve_collecting_events(&engine, &addr)
            .await
            .0
            .expect("multi-group codegen target must resolve");

        assert_eq!(
            std::fs::read(pkg_dir.join("a.txt"))?,
            b"AAA\n",
            "output group `ga` must be written back",
        );
        assert_eq!(
            std::fs::read(pkg_dir.join("b.txt"))?,
            b"BBB\n",
            "output group `gb` must be written back",
        );
        Ok(())
    }

    /// in_place targets persist two cache revisions per state (primary +
    /// fixpoint), so their GC `history` is doubled at eval time (on the def both
    /// GC paths read). copy / plain targets keep their declared history.
    #[tokio::test]
    async fn in_place_doubles_gc_history() -> anyhow::Result<()> {
        let (engine, _root) = engine_with_home_fs(vec![
            codegen_run_target("//pkg:fmt", "in_place", &["in.txt"], "true"),
            codegen_run_target("//pkg:gen", "copy", &["*.gen"], "echo x > out.gen"),
        ])?;
        let rs = engine.new_state();

        let fmt = Arc::clone(&engine)
            .get_def(rs.clone(), &hmodel::htaddr::parse_addr("//pkg:fmt")?)
            .await?;
        assert_eq!(
            fmt.target_def.cache.history, 2,
            "in_place target must double the default history (1 → 2)",
        );

        let gen_def = Arc::clone(&engine)
            .get_def(rs.clone(), &hmodel::htaddr::parse_addr("//pkg:gen")?)
            .await?;
        assert_eq!(
            gen_def.target_def.cache.history, 1,
            "copy target keeps its declared history",
        );
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Terminal forwarding across transparent groups.
    //
    // `TtyReader` (crates/tui/src/tui/tty.rs) owns fd 0 exclusively and the TUI
    // pause is not refcounted, so at most one target per request may hold the
    // terminal. These tests pin the rule that enforces it: a run is interactive
    // only when it resolves to exactly one target that executes.
    // ----------------------------------------------------------------------

    /// Observes the [`InteractiveWrapper`] the way fd 0 experiences it: how many
    /// targets asked for the terminal, and how many held it *at the same time*.
    /// `max_live > 1` is the two-`TtyReader`s-on-one-fd bug.
    #[derive(Default)]
    struct TerminalProbe {
        calls: AtomicUsize,
        live: AtomicUsize,
        max_live: AtomicUsize,
    }

    /// Wrapper that records its own concurrency, then runs the target.
    ///
    /// The assertions that matter are on `calls`, which is 0-or-1 by
    /// construction and so deterministic. The sleep only sharpens `max_live`:
    /// it is an await point every sibling reaches before any of them finishes,
    /// so with enough execute-semaphore permits (hence `parallelism: Some(4)`)
    /// a shared terminal reads as 2 rather than 1. It cannot turn a red
    /// `calls` assertion green.
    fn probe_wrapper(probe: SArc<TerminalProbe>) -> InteractiveWrapper {
        SArc::new(move |inner: InteractiveInner| {
            let probe = SArc::clone(&probe);
            Box::pin(async move {
                probe.calls.fetch_add(1, Ordering::SeqCst);
                let live = probe.live.fetch_add(1, Ordering::SeqCst) + 1;
                probe.max_live.fetch_max(live, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                let res = inner(None, None, None, None).await;
                probe.live.fetch_sub(1, Ordering::SeqCst);
                res.map(|_| TerminalUse::default())
            })
        })
    }

    /// Test driver for the terminal tests. A spec carrying `group = [addr, …]`
    /// parses as a transparent group over those addrs; anything else is a leaf
    /// that executes (and so reaches the interactive wrapper). A leaf carrying
    /// `fail = true` returns a [`ProcessFailed`] over a real log file, so the
    /// recorded failure's log tail can be asserted.
    struct TerminalDriver {
        runs: SArc<AtomicUsize>,
        shell_runs: SArc<AtomicUsize>,
        log_path: std::path::PathBuf,
        /// Set once a `wait` leaf's run has started: what a `fail_late`
        /// leaf waits for, so the stop lands on a run in progress.
        waiting: SArc<std::sync::atomic::AtomicBool>,
        /// Set when a `wait` leaf's run gave up on its stop (see
        /// [`TerminalDriver::wait_for_stop`]).
        never_stopped: SArc<std::sync::atomic::AtomicBool>,
    }

    /// Label on a leaf whose `run` holds its thread until it is told to stop,
    /// then reports the stop as a failure of its own (as exec reports the
    /// signal it was killed by, and as its `block_in_place` output park on
    /// macOS holds the thread): a run fail-fast stops.
    const WAIT_LABEL: &str = "terminal-test:wait";
    /// Label on a leaf that fails as `fail` does, once a `wait` leaf's run
    /// has started.
    const FAIL_LATE_LABEL: &str = "terminal-test:fail_late";

    /// Label the driver stamps on a leaf whose `run` must fail; `TargetSpec`
    /// config is not visible from `run`, so the marker rides on the `TargetDef`.
    const FAIL_LABEL: &str = "terminal-test:fail";
    /// Label on a leaf whose `run` succeeds with two artifacts of one name, so
    /// the cache store refuses them: a failure after a run that went fine.
    const DUP_LABEL: &str = "terminal-test:dup";
    /// Label on a leaf whose `run` succeeds declaring a host path that does
    /// not exist, refused before the entry is written: a failure past the run.
    const BADOUT_LABEL: &str = "terminal-test:badout";

    #[async_trait]
    impl RawDriver for TerminalDriver {
        fn config(&self, _req: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
            Ok(DriverConfigResponse {
                name: "terminal".to_string(),
            })
        }
        fn schema(&self) -> crate::engine::driver::DriverSchema {
            crate::engine::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            req: ParseRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            let transparent = req.target_spec.config.contains_key("group");
            let key = if transparent { "group" } else { "deps" };
            let members = match req.target_spec.config.get(key) {
                Some(hcore::htvalue::Value::List(items)) => items
                    .iter()
                    .map(|v| match v {
                        hcore::htvalue::Value::String(s) => {
                            crate::engine::driver::TargetAddr::parse(
                                s,
                                &req.target_spec.addr.package,
                            )
                        }
                        other => anyhow::bail!("member must be a string, got {other:?}"),
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
                _ => vec![],
            };
            let inputs = members
                .into_iter()
                .enumerate()
                .map(|(i, r#ref)| Input {
                    dep_name: String::new(),
                    r#ref,
                    mode: crate::engine::driver::targetdef::InputMode::Standard,
                    origin_id: format!("group:{i}"),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                    origin: crate::engine::driver::targetdef::InputOrigin::Unspecified,
                })
                .collect();
            let flag = |key: &str| {
                matches!(
                    req.target_spec.config.get(key),
                    Some(hcore::htvalue::Value::Bool(true))
                )
            };
            let labels = [
                (flag("fail"), FAIL_LABEL),
                (flag("dup"), DUP_LABEL),
                (flag("badout"), BADOUT_LABEL),
                (flag("wait"), WAIT_LABEL),
                (flag("fail_late"), FAIL_LATE_LABEL),
            ]
            .into_iter()
            .filter(|&(on, _)| on)
            .map(|(_, label)| label.to_string())
            .collect();
            // `entrypoint = true`: invoked through `Engine::invoke`, not built.
            let entrypoint = matches!(
                req.target_spec.config.get("entrypoint"),
                Some(hcore::htvalue::Value::Bool(true))
            )
            .then(|| {
                crate::engine::driver::targetdef::Entrypoint::new(
                    false,
                    crate::engine::driver::targetdef::Workdir::Sandbox,
                )
            });
            Ok(ParseResponse {
                target_def: TargetDef {
                    addr: req.target_spec.addr.clone(),
                    labels,
                    inputs,
                    outputs: if transparent {
                        vec![]
                    } else {
                        vec![Output {
                            group: "main".to_string(),
                            paths: vec![],
                        }]
                    },
                    cache: if transparent {
                        CacheConfig::off()
                    } else {
                        CacheConfig::on(false)
                    },
                    hash: req.target_spec.addr.format().into_bytes(),
                    transparent,
                    entrypoint,
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            req: RunRequest<'a, 'io>,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let labelled = |label: &str| req.target.labels.iter().any(|l| l == label);
            if labelled(WAIT_LABEL) {
                return Err(self.wait_for_stop(ctoken));
            }
            if labelled(FAIL_LATE_LABEL) {
                while !self.waiting.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            if labelled(FAIL_LABEL) || labelled(FAIL_LATE_LABEL) {
                // In the sandbox, where the engine reads a log from.
                std::fs::create_dir_all(&req.sandbox_dir)?;
                let log = req.sandbox_dir.join("log.txt");
                std::fs::copy(&self.log_path, &log)?;
                return Err(hplugin::error::with_failure_artifacts(
                    crate::engine::error::ProcessFailed::new("exit status: 1", None).into(),
                    vec![hplugin::error::log_file_artifact(&log).expect("utf-8 path")],
                )
                .context("driver run"));
            }
            let out = outputartifact::OutputArtifact {
                group: "main".to_string(),
                name: "out".to_string(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                    data: b"hi".to_vec(),
                    path: "out".to_string(),
                    x: false,
                }),
                hashout: "feedface".to_string(),
            };
            let artifacts = if req.target.labels.iter().any(|l| l == DUP_LABEL) {
                vec![out.clone(), out]
            } else {
                vec![out]
            };
            // A host path that does not exist: refused before the entry is
            // written, a failure past the run.
            let host_paths = if req.target.labels.iter().any(|l| l == BADOUT_LABEL) {
                vec![hplugin::driver::HostPath::new(
                    &req.sandbox_dir
                        .join("missing-host-path")
                        .display()
                        .to_string(),
                )?]
            } else {
                vec![]
            };
            Ok(RunResponse {
                artifacts,
                host_paths,
                ..Default::default()
            })
        }
        async fn run_shell<'a, 'io>(
            &self,
            req: RunRequest<'a, 'io>,
            ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            self.shell_runs.fetch_add(1, Ordering::SeqCst);
            if req.target.labels.iter().any(|l| l == WAIT_LABEL) {
                return Err(self.wait_for_stop(ctoken));
            }
            Ok(RunResponse::default())
        }
    }

    impl TerminalDriver {
        /// A `wait` leaf's run: holds its thread until `ctoken` says stop, so
        /// an abort of its task cannot land before it returns, then reports
        /// the stop as the signal it died of.
        ///
        /// Gives up after 20s and says so in `never_stopped`: a run that is
        /// never told to stop (one that held its caller's stack, so the
        /// caller never heard the sibling fail) fails the test rather than
        /// hanging it.
        fn wait_for_stop(&self, ctoken: &(dyn Cancellable + Send + Sync)) -> anyhow::Error {
            self.waiting.store(true, Ordering::SeqCst);
            let started = std::time::Instant::now();
            let stopped = tokio::task::block_in_place(|| {
                while !ctoken.is_cancelled() {
                    if started.elapsed() > Duration::from_secs(20) {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                true
            });
            if !stopped {
                self.never_stopped.store(true, Ordering::SeqCst);
                return anyhow::anyhow!("never told to stop");
            }
            crate::engine::error::ProcessFailed::new("signal: interrupt", None).into()
        }
    }

    /// Provider serving a fixed set of `TargetSpec`s. Listable, so the batch
    /// (matcher) path can be driven through it as well as `result_addr`.
    struct SpecsProvider {
        targets: Vec<TargetSpec>,
    }

    impl crate::engine::provider::Provider for SpecsProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "specs".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            let items: Vec<anyhow::Result<ListResponse>> = self
                .targets
                .iter()
                .filter(|t| t.addr.package == req.package)
                .map(|t| Ok(ListResponse::addr_only(t.addr.clone())))
                .collect();
            Box::pin(async move {
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            let mut pkgs: Vec<PkgBuf> = Vec::new();
            for t in &self.targets {
                if !pkgs.contains(&t.addr.package) {
                    pkgs.push(t.addr.package.clone());
                }
            }
            let items: Vec<anyhow::Result<ListPackageResponse>> = pkgs
                .into_iter()
                .map(|pkg| Ok(ListPackageResponse { pkg }))
                .collect();
            Box::pin(async move {
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let found = self.targets.iter().find(|t| t.addr == req.addr).cloned();
            Box::pin(async move {
                match found {
                    Some(target_spec) => Ok(GetResponse::new(target_spec)),
                    None => Err(GetError::NotFound),
                }
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    /// A transparent group over `members`.
    fn group_spec(addr: &str, members: &[&str]) -> anyhow::Result<TargetSpec> {
        Ok(TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr)?,
            driver: "terminal".to_string(),
            config: HashMap::from([(
                "group".to_string(),
                hcore::htvalue::Value::List(
                    members
                        .iter()
                        .map(|m| hcore::htvalue::Value::String((*m).to_string()))
                        .collect(),
                ),
            )]),
            ..Default::default()
        })
    }

    /// An executable leaf; `fail` makes its `run` return a `ProcessFailed`.
    fn leaf_spec(addr: &str, fail: bool) -> anyhow::Result<TargetSpec> {
        let mut config = HashMap::new();
        if fail {
            config.insert("fail".to_string(), hcore::htvalue::Value::Bool(true));
        }
        Ok(TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr)?,
            driver: "terminal".to_string(),
            config,
            ..Default::default()
        })
    }

    /// An executable leaf with real (non-group) dependencies — the path
    /// `inputs_result_exec` resolves with `ResultOptions::default()`.
    fn leaf_with_deps_spec(addr: &str, deps: &[&str]) -> anyhow::Result<TargetSpec> {
        Ok(TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr)?,
            driver: "terminal".to_string(),
            config: HashMap::from([(
                "deps".to_string(),
                hcore::htvalue::Value::List(
                    deps.iter()
                        .map(|d| hcore::htvalue::Value::String((*d).to_string()))
                        .collect(),
                ),
            )]),
            ..Default::default()
        })
    }

    struct TerminalHarness {
        engine: Arc<Engine>,
        probe: SArc<TerminalProbe>,
        runs: SArc<AtomicUsize>,
        shell_runs: SArc<AtomicUsize>,
        /// Set when a `wait` leaf's run gave up waiting for its stop.
        never_stopped: SArc<std::sync::atomic::AtomicBool>,
        _root: tempfile::TempDir,
        _logs: tempfile::TempDir,
    }

    /// Engine wired to [`TerminalDriver`] + [`SpecsProvider`], with a 12-line
    /// process log on disk for the failing-leaf case.
    fn terminal_harness(targets: Vec<TargetSpec>) -> anyhow::Result<TerminalHarness> {
        let root = tempdir()?;
        let logs = tempdir()?;
        let log_path = logs.path().join("log.txt");
        std::fs::write(
            &log_path,
            (1..=12).map(|i| format!("line{i}\n")).collect::<String>(),
        )?;

        let runs = SArc::new(AtomicUsize::new(0));
        let shell_runs = SArc::new(AtomicUsize::new(0));
        let mut engine = Engine::new(Config {
            // Enough workers that concurrent members are genuinely concurrent —
            // otherwise the execute semaphore would serialize them and hide the
            // shared-terminal overlap this suite is looking for.
            parallelism: Some(4),
            ..Config::for_tests(root.path())
        })?;
        let waiting: SArc<std::sync::atomic::AtomicBool> = SArc::default();
        let never_stopped: SArc<std::sync::atomic::AtomicBool> = SArc::default();
        engine.register_driver(
            enclose!((runs, shell_runs, log_path, never_stopped) move |_| {
                Box::new(TerminalDriver {
                    runs,
                    shell_runs,
                    log_path,
                    waiting,
                    never_stopped,
                })
            }),
        )?;
        engine.register_provider(move |_| Box::new(SpecsProvider { targets }))?;
        Ok(TerminalHarness {
            engine: Arc::new(engine),
            probe: SArc::new(TerminalProbe::default()),
            runs,
            shell_runs,
            never_stopped,
            _root: root,
            _logs: logs,
        })
    }

    impl TerminalHarness {
        fn opts(&self, shell: bool) -> ResultOptions {
            ResultOptions {
                shell,
                interactive: Some(probe_wrapper(SArc::clone(&self.probe))),
                ..Default::default()
            }
        }

        /// `--shell=addr`, as the CLI builds it: the address to enter plus the
        /// terminal it gets — the same probe wrapper `opts` hands out, so both
        /// forms are counted the same way.
        fn shell_target(&self, addr: &str) -> anyhow::Result<ShellTarget> {
            Ok(ShellTarget {
                addr: hmodel::htaddr::parse_addr(addr)?,
                terminal: Some(probe_wrapper(SArc::clone(&self.probe))),
            })
        }

        /// A request naming `--shell=addr`, built the way `heph run` builds
        /// one: the shell target is fixed at construction.
        fn state_with_shell(
            &self,
            addr: &str,
            fail_fast: bool,
        ) -> anyhow::Result<Arc<RequestState>> {
            Ok(self.state_with(self.shell_target(addr)?, fail_fast))
        }

        fn state_with(&self, target: ShellTarget, fail_fast: bool) -> Arc<RequestState> {
            self.engine.new_state_with_shell(
                fail_fast,
                None,
                hcore::pending::Pending::new_counter(),
                Engine::DEFAULT_LOG_TAIL_LINES,
                None,
                Some(target),
            )
        }
    }

    /// Reproduction for the shared-tty bug: a group with two uncached members
    /// used to propagate `interactive` to both, so both built a `TtyReader` on
    /// fd 0, both paused/resumed the TUI, and whichever finished first restored
    /// blocking mode on the fd its sibling was still reading. No member may get
    /// the terminal — and in particular two of them may never hold it at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_member_group_forwards_the_terminal_to_no_member() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            2,
            "both members must still execute",
        );
        assert_eq!(
            h.probe.max_live.load(Ordering::SeqCst),
            0,
            "no group member may own the terminal",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "the interactive wrapper must not reach any group member",
        );
        Ok(())
    }

    /// The rule is "exactly one target that executes", not "groups are never
    /// interactive": a group used as an alias is its member, at any nesting
    /// depth. `//pkg:g0` → `//pkg:g1` → `//pkg:a` must hand the terminal to
    /// `//pkg:a` exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_member_group_forwards_the_terminal_through_nesting() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g0", &["//pkg:g1"])?,
            group_spec("//pkg:g1", &["//pkg:a"])?,
            leaf_spec("//pkg:a", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g0")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "a nested single-member group is its member: it keeps the terminal",
        );
        assert_eq!(
            h.probe.max_live.load(Ordering::SeqCst),
            1,
            "…and exactly one holder at a time",
        );
        Ok(())
    }

    /// `--shell` on a group that is not a single target is refused at the group
    /// frame, with a message naming the group, its members, and the command to
    /// run instead. Previously the member frames bailed with "cannot use --shell
    /// in non-interactive mode", which is false — the user *is* on a terminal.
    #[tokio::test]
    async fn shell_on_multi_member_group_names_the_members() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        let err = Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(true))
            .await
            .err()
            .expect("--shell on a multi-member group must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--shell needs exactly one target"),
            "msg: {msg}"
        );
        assert!(
            msg.contains("//pkg:g is a group with 2 members"),
            "msg: {msg}"
        );
        assert!(msg.contains("members: //pkg:a, //pkg:b"), "msg: {msg}");
        // The action must be the form that actually resolves the ambiguity being
        // reported — the flag value, applied to the run the user asked for.
        assert!(
            msg.contains("try: heph run --shell=//pkg:a //pkg:g"),
            "msg: {msg}"
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "no member may be entered once --shell is refused",
        );
        Ok(())
    }

    /// …and `--shell` on a single-member group shells into that member, because
    /// an alias *is* its target.
    #[tokio::test]
    async fn shell_on_single_member_group_shells_into_the_member() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a"])?,
            leaf_spec("//pkg:a", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(true))
            .await?;

        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "the single member must be shelled into",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "…through the interactive wrapper, exactly once",
        );
        Ok(())
    }

    /// `classify_failure` drops the captured log tail for interactive targets on
    /// the grounds that their output already streamed to the terminal. A group
    /// member never streamed anything, so while `interactive` was propagated to
    /// members a failing one lost its log tail — `heph run //pkg:group` gave
    /// *worse* diagnostics than `heph run //...`. Not forwarding the terminal
    /// restores it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failing_member_of_multi_member_group_keeps_its_log_tail() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", true)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;
        let failing = hmodel::htaddr::parse_addr("//pkg:a")?;

        Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(false))
            .await
            .err()
            .expect("a failing member must fail the group");

        let recorded = rs.get_failure(&failing).expect("failure must be recorded");
        let tail =
            recorded_tail(&recorded).expect("a non-interactive member keeps its process log tail");
        assert!(tail.text.contains("line12"), "tail: {}", tail.text);
        Ok(())
    }

    /// The general rule the transparent-group gate is an instance of:
    /// dependencies never inherit the terminal.
    ///
    /// Characterization rather than a mutation-provable assertion —
    /// deps are built by `meta` while computing the parent's `hashin`, and
    /// `meta` is memoized per addr with no `opts` in scope, so there is no line
    /// to flip. (Verified: deliberately handing the wrapper to
    /// `inputs_result_exec` changes nothing, because by then every dep is
    /// already a memoizer hit.) The test guards against a future refactor that
    /// threads the caller's options into either path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deps_never_inherit_the_terminal() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_with_deps_spec("//pkg:root", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:root")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(h.runs.load(Ordering::SeqCst), 3, "root plus both deps run");
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "only the requested target may own the terminal",
        );
        assert_eq!(h.probe.max_live.load(Ordering::SeqCst), 1);
        Ok(())
    }

    /// Third leg: a batch (matcher) request is many targets, so none of them
    /// gets the terminal — `Engine::result` clears `interactive` up front.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batch_matcher_forwards_the_terminal_to_nobody() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        Arc::clone(&h.engine)
            .result(rs, &matcher, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(h.runs.load(Ordering::SeqCst), 2, "both targets must run");
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "a multi-target selection gives the terminal to nobody",
        );
        Ok(())
    }

    /// The composition the commit claims to handle "at any nesting depth": the
    /// terminal is forwarded through a single-member group and then dropped by
    /// the multi-member group beneath it. This is the only path where the
    /// `take()` runs on a wrapper that was actually forwarded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_member_group_under_single_member_group_drops_the_terminal() -> anyhow::Result<()>
    {
        let h = terminal_harness(vec![
            group_spec("//pkg:g0", &["//pkg:g1"])?,
            group_spec("//pkg:g1", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g0")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(h.runs.load(Ordering::SeqCst), 2, "both members must run");
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "the forwarded terminal must be dropped at the multi-member frame",
        );
        Ok(())
    }

    /// A group listing the same member twice (different output filters) is
    /// still one executing target: both entries share the addr-keyed
    /// `mem_locked_result` / `mem_execute_cache` cells, so there is exactly one
    /// execute and exactly one terminal holder. Counting input *entries* rather
    /// than distinct members would drop the terminal here and print "a group
    /// with 2 members: //pkg:a, //pkg:a".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn group_listing_one_member_twice_is_still_a_single_target() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:a"])?,
            leaf_spec("//pkg:a", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(h.runs.load(Ordering::SeqCst), 1, "one target, one execute");
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "one distinct member is one target: it keeps the terminal",
        );
        Ok(())
    }

    /// An empty group is legal (`group(name = "g")` with no `deps`). It runs
    /// nothing, so it needs no terminal — and nothing may index `inputs[0]`.
    #[tokio::test]
    async fn empty_group_runs_nothing_and_takes_no_terminal() -> anyhow::Result<()> {
        let h = terminal_harness(vec![group_spec("//pkg:g", &[])?])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        assert_eq!(h.probe.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    /// …and `--shell` on it still says something actionable, even with no
    /// member to name.
    #[tokio::test]
    async fn shell_on_empty_group_reports_zero_members() -> anyhow::Result<()> {
        let h = terminal_harness(vec![group_spec("//pkg:g", &[])?])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        let err = Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(true))
            .await
            .err()
            .expect("--shell on an empty group must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("is a group with 0 members"), "msg: {msg}");
        assert!(msg.contains("the group is empty"), "msg: {msg}");
        // No member to name, so the action is discovery — and, like every other
        // `try:` line, runnable verbatim rather than a template.
        assert!(
            msg.contains("try: heph query //pkg"),
            "an actionable message must still name an action: {msg}",
        );
        Ok(())
    }

    /// `--shell` on a group nested inside a single-member group is the *same*
    /// user error as at the top, and must render the same way. It is a property
    /// of the request, not a target failure: `classify_failure` propagates it
    /// unchanged, so no failure is recorded and the CLI does not print a
    /// failed-target box for a group that never executed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_error_from_a_nested_group_is_not_recorded_as_a_target_failure()
    -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g0", &["//pkg:g1"])?,
            group_spec("//pkg:g1", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:g0")?;

        let err = Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(true))
            .await
            .err()
            .expect("--shell on a nested multi-member group must fail");
        assert!(
            downcast_chain_ref::<ShellNeedsSingleTarget>(&err).is_some(),
            "the request-shape error must survive the nesting: {err:#}",
        );
        assert!(
            msg_names_group(&err, "//pkg:g1"),
            "the message must name the group that is not a single target: {err:#}",
        );
        assert!(
            rs.take_failures().is_empty(),
            "a request-shape error is nobody's target failure",
        );
        Ok(())
    }

    fn msg_names_group(err: &anyhow::Error, addr: &str) -> bool {
        format!("{err:#}").contains(addr)
    }

    /// `--shell` with a multi-target selection is refused once, naming the
    /// selection — not once per matched target with "cannot use --shell in
    /// non-interactive mode", which is false for a user sitting at a terminal.
    #[tokio::test]
    async fn shell_with_a_multi_target_selection_names_the_selection() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.engine.new_state();
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        let err = Arc::clone(&h.engine)
            .result(rs, &matcher, OutputMatcher::All, &h.opts(true))
            .await
            .err()
            .expect("--shell on a selection must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--shell needs exactly one target"),
            "msg: {msg}"
        );
        assert!(msg.contains("selects many"), "msg: {msg}");
        assert!(
            !msg.contains("non-interactive mode"),
            "the user is on a terminal; do not claim otherwise: {msg}",
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            0,
            "nothing may run once --shell is refused",
        );
        Ok(())
    }

    /// `--shell` on a single target with no terminal attached is refused with
    /// a typed error naming the addr and the next action — not a bare
    /// `anyhow::bail!` string with neither.
    #[tokio::test]
    async fn shell_without_a_terminal_names_the_addr_and_the_next_step() -> anyhow::Result<()> {
        let h = terminal_harness(vec![leaf_spec("//pkg:a", false)?])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;
        let opts = ResultOptions {
            shell: true,
            interactive: None,
            ..Default::default()
        };

        let err = Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &opts)
            .await
            .err()
            .expect("--shell with no terminal must fail");

        let typed = downcast_chain_ref::<ShellNeedsSingleTarget>(&err)
            .expect("must be the typed shell error, not a bare anyhow string");
        assert!(
            matches!(typed, ShellNeedsSingleTarget::NotInteractive { addr } if addr.format() == "//pkg:a"),
            "the error must carry the addr that was refused: {err:#}"
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("//pkg:a"), "msg: {msg}");
        assert!(
            msg.contains("try: run `heph run --shell //pkg:a`"),
            "an actionable message must name the next command: {msg}"
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            0,
            "nothing may run once --shell is refused",
        );
        Ok(())
    }

    /// The warm path: a single-member group whose member is already cached
    /// executes nothing, so it takes no terminal — `probe.calls` counts
    /// executes, and the whole suite rests on that. `--shell` still shells in,
    /// because the shell path is never served from cache.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cached_single_member_group_takes_no_terminal_but_still_shells() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a"])?,
            leaf_spec("//pkg:a", false)?,
        ])?;
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        // Cold: executes, and takes the terminal.
        let rs = h.engine.new_state();
        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        assert_eq!(h.probe.calls.load(Ordering::SeqCst), 1);

        // Warm: cache hit, nothing executes, nothing needs the terminal.
        let rs = h.engine.new_state();
        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await?;
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            1,
            "warm run must not execute"
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "a cache hit needs no terminal",
        );

        // …but `--shell` is never a cache hit.
        let rs = h.engine.new_state();
        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(true))
            .await?;
        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "--shell on a cached alias still shells into the member",
        );
        assert_eq!(h.probe.calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// The codegen write-back must not run on a tokio worker.
    ///
    /// It is the heaviest synchronous read on the result path: it walks every
    /// generated file, pulls its bytes out of the cache, reads the tree file back
    /// and (when frozen) diffs the two. The cache read underneath additionally
    /// parks the calling thread until any queued sqlite write to that artifact
    /// has been committed — and the artifacts it walks come straight from
    /// `cache_locally`, which queues them.
    ///
    /// The content records whether it was walked inside a `blocking::run` job
    /// (`hcore::blocking::in_blocking_job` is the witness — tokio's blocking
    /// threads carry no distinguishing name). Asserted positively: "not on a
    /// worker" would pass vacuously, since `#[tokio::test]` runs the body on
    /// the test thread.
    #[tokio::test]
    async fn codegen_write_back_runs_off_the_runtime_workers() -> anyhow::Result<()> {
        use crate::engine::driver::targetdef::path;

        /// A one-file tar that records whether its walk ran inside a
        /// `blocking::run` job.
        struct ThreadRecordingTar {
            bytes: Vec<u8>,
            in_job: Arc<std::sync::Mutex<Option<bool>>>,
        }

        impl Content for ThreadRecordingTar {
            fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
                Ok(Box::new(std::io::Cursor::new(self.bytes.clone())))
            }
            fn walk(
                &self,
            ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>
            {
                *self.in_job.lock().expect("witness slot") =
                    Some(hcore::blocking::in_blocking_job());
                Ok(Box::new(hcore::hartifactcontent::tar::TarWalker::new(
                    std::io::Cursor::new(self.bytes.clone()),
                )?))
            }
            fn hashout(&self) -> anyhow::Result<String> {
                Ok("HO".to_string())
            }
        }

        let root = tempdir()?;
        let engine = Arc::new(Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?);

        // Both codegen modes go through one pass, so one witness covers both.
        // `copy` is the one exercised here: `in_place` would also run the
        // write-back guard, which re-resolves the target's inputs and needs a real
        // provider behind the addr — beside the point of this test.
        let build = |mode: path::CodegenMode, name: &str| -> anyhow::Result<_> {
            let mut packer = hcore::hartifactcontent::tar::TarPacker::new();
            packer.create_raw(b"generated\n".to_vec(), name, false);
            let mut bytes = Vec::new();
            packer.pack(&mut bytes)?;
            let in_job = Arc::new(std::sync::Mutex::new(None));
            let def = LinkedTargetDef {
                target: Arc::new(TargetDef {
                    addr: hmodel::htaddr::parse_addr("//pkg:gen")?,
                    outputs: vec![crate::engine::driver::targetdef::Output {
                        group: "out".to_string(),
                        paths: vec![path::Path {
                            content: path::Content::FilePath(name.to_string()),
                            codegen_tree: mode,
                            collect: false,
                        }],
                    }],
                    cache: crate::engine::driver::targetdef::CacheConfig::on(false),
                    ..Default::default()
                }),
                inputs: Vec::new(),
            };
            let cached = vec![ResultArtifact {
                content: Arc::new(ThreadRecordingTar {
                    bytes,
                    in_job: Arc::clone(&in_job),
                }),
                group: "out".to_string(),
                r#type: ManifestArtifactType::Output,
            }];
            Ok((def, cached, in_job))
        };

        // The artifacts are supplied, so the `LockedResolution` is never consulted.
        let (def, cached, in_job) = build(path::CodegenMode::Copy, "gen.txt")?;
        let locked = LockedResolution {
            guard: None,
            executed: None,
            manifest: None,
            manifest_meta: None,
            remote: RemoteCell::new(),
            hit: None,
            rebuilt: Default::default(),
        };
        Arc::clone(&engine)
            .materialize_codegen_inner(engine.new_state(), &def, "hashin", &locked, cached, false)
            .await?;
        assert_eq!(
            std::fs::read_to_string(root.path().join("gen.txt"))?,
            "generated\n",
            "the tree must actually be written back",
        );
        assert_eq!(
            *in_job.lock().expect("witness slot"),
            Some(true),
            "the codegen write-back must run inside a blocking::run job (None = never walked)"
        );
        Ok(())
    }

    /// An engine with no provider, and `//pkg:fix`, an `in_place` target that
    /// writes back on failure, plus the error of a run of it that exited 1
    /// and collected one fix.
    fn failed_in_place_run() -> anyhow::Result<(
        tempfile::TempDir,
        Arc<Engine>,
        LinkedTargetDef,
        anyhow::Error,
    )> {
        use crate::engine::driver::outputartifact::{ContentRaw, OutputArtifact, Type};
        use crate::engine::driver::targetdef::path;
        let root = tempdir()?;
        let engine = Arc::new(Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?);
        let def = LinkedTargetDef {
            target: Arc::new(TargetDef {
                addr: hmodel::htaddr::parse_addr("//pkg:fix")?,
                outputs: vec![crate::engine::driver::targetdef::Output {
                    group: "out".to_string(),
                    paths: vec![path::Path {
                        content: path::Content::FilePath("pkg/a.go".to_string()),
                        codegen_tree: path::CodegenMode::InPlace {
                            write_on_failure: true,
                        },
                        collect: false,
                    }],
                }],
                ..Default::default()
            }),
            inputs: Vec::new(),
        };
        let err = hplugin::error::with_failure_write_back(
            anyhow::Error::new(hplugin::error::ProcessFailed::new(
                "exit status: 1",
                Some(hplugin::error::Exit::Code(1)),
            )),
            vec![OutputArtifact {
                group: "out".to_string(),
                name: "out".to_string(),
                r#type: Type::Output,
                content: crate::engine::driver::outputartifact::Content::Raw(ContentRaw {
                    data: b"fixed\n".to_vec(),
                    path: "pkg/a.go".to_string(),
                    x: false,
                }),
                hashout: String::new(),
            }],
        );
        Ok((root, engine, def, err))
    }

    /// Only a source that really moved reads as `MovedSource`. A guard that
    /// could not run — here, listing the inputs of an addr no provider knows —
    /// is a failed write: `WriteFailed` in the fixes (U37), and a context line
    /// on the tool's error.
    #[tokio::test]
    async fn a_guard_that_cannot_run_is_not_a_moved_source() -> anyhow::Result<()> {
        let (root, engine, def, err) = failed_in_place_run()?;
        let got = engine
            .materialize_codegen_on_failure(&engine.new_state(), &def, false, &err)
            .await;
        assert_eq!(
            got.fixes,
            Some(hplugin::error::FailureFixes::NotWritten(
                hplugin::error::FixesNotWritten::WriteFailed
            )),
            "{got:?}"
        );
        let line = got.error.expect("a context line");
        assert!(
            line.to_string()
                .starts_with("in_place fixes not written: listing the inputs of //pkg:fix"),
            "{line}"
        );
        assert!(
            line.detail()
                .first()
                .is_some_and(|f| f.starts_with("listing the inputs of //pkg:fix")),
            "the detail drops the box's prefix: {line}"
        );
        assert!(!root.path().join("pkg/a.go").exists(), "nothing written");

        let moved = FailureWriteBackRan::from_guard(
            anyhow::Error::new(MovedSourceError("it changed while it ran".to_string()))
                .context("guarding"),
        )
        .report(&def.target.addr, root.path(), &Default::default());
        assert_eq!(
            moved.fixes,
            Some(hplugin::error::FailureFixes::NotWritten(
                hplugin::error::FixesNotWritten::MovedSource
            ))
        );
        // The guard's chain, frame by frame, never joined into one text.
        assert!(
            matches!(
                &moved.error,
                Some(hplugin::error::FixesNotWrittenWhy::Refused(frames))
                    if *frames == ["guarding", "it changed while it ran"]
            ),
            "{:?}",
            moved.error
        );
        Ok(())
    }

    /// I7 / P21: a failed write-back's `warn` line is the scrubbed one-line
    /// message; the raw chain, secret included, is logged at `debug` only.
    /// The secret is handed to the request as the target's scrub, as a
    /// credential's value is, and planted in the write's error.
    #[tokio::test]
    async fn warn_log_of_failure_is_scrubbed() -> anyhow::Result<()> {
        const SECRET: &str = "plantedS3cr3tT0kenValue";
        let (root, engine, def, _err) = failed_in_place_run()?;
        let rs = engine.new_state();
        rs.add_scrub(&def.target.addr, [SECRET.to_string()]);
        let failed = FailureWriteBackRan::Failed(
            anyhow::anyhow!("the server answered: Authorization: Bearer {SECRET}")
                .context("listing the inputs of //pkg:fix"),
        );
        let (got, log) = capture_logs(tracing_subscriber::filter::LevelFilter::DEBUG, async {
            failed.report(
                &def.target.addr,
                root.path(),
                &rs.scrub_for(&[&def.target.addr]),
            )
        })
        .await;
        assert!(got.error.is_some(), "the write-back failed: {got:?}");

        let lines = |level: &str| -> Vec<&str> {
            log.lines()
                .filter(|l| l.contains(level) && l.contains("in_place write-back on failure"))
                .collect()
        };
        let warns = lines(" WARN ");
        let [warn] = warns.as_slice() else {
            panic!("one warn line:\n{log}");
        };
        assert!(!warn.contains(SECRET), "the warn line is scrubbed: {warn}");
        assert!(
            warn.contains("[redacted]"),
            "the warn line says what it scrubbed: {warn}"
        );
        assert!(
            warn.contains("listing the inputs of"),
            "the warn line keeps the message: {warn}"
        );
        assert!(
            log.lines()
                .filter(|l| l.contains(SECRET))
                .all(|l| l.contains("DEBUG")),
            "the secret appears at debug only:\n{log}"
        );
        assert!(
            lines("DEBUG").iter().any(|l| l.contains(SECRET)),
            "the raw chain is logged at debug:\n{log}"
        );
        Ok(())
    }

    /// Bare `--shell` on a plain single target enters it. The baseline the
    /// addressed form is measured against: no group, no selection, nothing to
    /// disambiguate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bare_shell_on_a_single_target_enters_it() -> anyhow::Result<()> {
        let h = terminal_harness(vec![leaf_spec("//pkg:a", false)?])?;
        let rs = h.engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(true))
            .await?;

        assert_eq!(h.shell_runs.load(Ordering::SeqCst), 1, "the target shells");
        assert_eq!(h.runs.load(Ordering::SeqCst), 0, "…instead of running");
        Ok(())
    }

    /// `--shell=ADDR` is the answer to the multi-member group refusal: the group
    /// still runs, and the named member is entered instead of run while its
    /// sibling builds normally.
    ///
    /// The refusal's own message names this command, so if the value were
    /// discarded the guidance would be a lie: the run would build both members
    /// and hand nobody a terminal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_picks_which_group_member_is_entered() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:a", true)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "the named member is entered",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "…through the terminal the caller handed over, which is how it knows",
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            1,
            "…and only the other member runs",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "exactly one target may hold the terminal",
        );
        assert_eq!(h.probe.max_live.load(Ordering::SeqCst), 1);
        Ok(())
    }

    /// Same for a multi-target selection, which bare `--shell` refuses outright.
    /// The named target is entered; every other matched target builds with no
    /// terminal at all, so the one-live-wrapper invariant holds unchanged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_picks_which_selected_target_is_entered() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:b", true)?;
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        Arc::clone(&h.engine)
            .result(rs.clone(), &matcher, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "the named target is entered",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "…through the terminal the caller handed over, which is how it knows",
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            1,
            "…and the rest of the selection still builds",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "a selection hands the terminal to the named target and nobody else",
        );
        Ok(())
    }

    /// The case `ResultOptions` structurally cannot reach: a target that is only
    /// a *dependency* of the run. `meta` has no `opts` in scope and
    /// `inputs_result_exec` re-fetches with `ResultOptions::default()`, so a
    /// per-frame shell flag would be gone by the time the dep resolves — which
    /// is why the shell target rides on the request instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_reaches_a_dependency_of_the_run() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_with_deps_spec("//pkg:root", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:a", true)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:root")?;

        Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(false))
            .await?;

        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "a dependency named with --shell= is entered",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "…through the terminal the caller handed over, which is how it knows",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "and it is the only holder of the terminal",
        );
        Ok(())
    }

    /// The same through `Engine::invoke`: `--shell=<dep of an entrypoint>`
    /// enters the dep as the entrypoint's closure builds, and the entrypoint
    /// then runs as asked. The request records the entry, so `heph run` has no
    /// "not part of this run" to say about a target that plainly was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_reaches_a_dependency_of_an_entrypoint() -> anyhow::Result<()> {
        let mut tool = leaf_with_deps_spec("//pkg:tool", &["//pkg:lib"])?;
        tool.config
            .insert("entrypoint".to_string(), hcore::htvalue::Value::Bool(true));
        let h = terminal_harness(vec![tool, leaf_spec("//pkg:lib", false)?])?;
        let rs = h.state_with_shell("//pkg:lib", true)?;
        let cwd = tempdir()?;
        let req = crate::engine::invoke::InvokeRequest::new(
            hmodel::htaddr::parse_addr("//pkg:tool")?,
            cwd.path(),
            Vec::new(),
        );

        let outcome = Arc::clone(&h.engine).invoke(rs.clone(), req).await?;

        assert!(
            matches!(
                outcome,
                crate::engine::invoke::InvokeOutcome::Exited(hcore::process::Exit::Code(0))
            ),
            "the entrypoint runs to completion: {outcome:?}",
        );
        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            1,
            "the dependency named with --shell= is entered",
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            1,
            "…and the entrypoint runs instead of shelling",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            1,
            "the caller's terminal is what the dependency was entered through",
        );
        Ok(())
    }

    /// `--shell=ADDR` naming a group is refused where the members are in hand.
    /// A transparent target never executes, so there is no sandbox to enter —
    /// and the actionable answer is one of its members, which only this frame
    /// knows.
    #[tokio::test]
    async fn shell_target_naming_a_group_names_its_members_instead() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:g", true)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:g")?;

        let err = Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &h.opts(false))
            .await
            .err()
            .expect("--shell= naming a group must fail");
        assert!(
            downcast_chain_ref::<ShellNeedsSingleTarget>(&err).is_some(),
            "err: {err:#}",
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("members: //pkg:a, //pkg:b"), "msg: {msg}");
        assert!(
            msg.contains("try: heph run --shell=//pkg:a //pkg:g"),
            "msg: {msg}",
        );
        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            0,
            "nothing may run once --shell is refused",
        );
        Ok(())
    }

    /// An address that exists but that nothing in the run resolves is **not
    /// fatal**: `--shell` is an interactive convenience, and a target that turns
    /// out not to be in the run is no reason to throw away a build that did
    /// exactly what was asked. What it may never be is *silent*: the request
    /// reports that nothing was entered, and `heph run` warns on that
    /// (`commands::run`'s tests own the warning itself).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_outside_the_run_is_not_entered_and_the_build_still_succeeds()
    -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:outside-a", false)?,
            leaf_spec("//pkg:outside-b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:outside-b", true)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:outside-a")?;

        Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(false))
            .await
            .expect("a --shell target outside the run must not fail the build");

        assert_eq!(h.runs.load(Ordering::SeqCst), 1, "the build still ran");
        assert_eq!(
            h.shell_runs.load(Ordering::SeqCst),
            0,
            "nothing was entered",
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "the caller's terminal must not be called for a target outside the run",
        );
        Ok(())
    }

    /// …and the same on the batch path, where every matched target is `is_top`
    /// and no single frame sees the whole run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_outside_a_selection_is_not_entered() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:sel-a", false)?,
            leaf_spec("//pkg:sel-b", false)?,
            leaf_spec("//other:sel-c", false)?,
        ])?;
        let rs = h.state_with_shell("//other:sel-c", true)?;
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        Arc::clone(&h.engine)
            .result(rs.clone(), &matcher, OutputMatcher::All, &h.opts(false))
            .await
            .expect("a --shell target outside the selection must not fail the batch");

        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            2,
            "the selection still built"
        );
        assert_eq!(
            h.probe.calls.load(Ordering::SeqCst),
            0,
            "nothing in the selection took the caller's terminal",
        );
        Ok(())
    }

    /// An address no target has does not fail the build either: the engine
    /// neither refuses it nor enters anything. (`heph run` looks it up before
    /// the run and warns; that lookup is not the engine's.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shell_target_that_does_not_exist_does_not_fail_the_build() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            leaf_spec("//pkg:typo-a", false)?,
            leaf_spec("//pkg:typo-b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:nosuchtarget", true)?;
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        Arc::clone(&h.engine)
            .result(rs.clone(), &matcher, OutputMatcher::All, &h.opts(false))
            .await
            .expect("a mistyped --shell target must not fail the build");

        assert_eq!(
            h.runs.load(Ordering::SeqCst),
            2,
            "the build proceeds; a bail would have left this at 0",
        );
        assert_eq!(h.probe.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    /// A `--shell=` refusal raised by one matched target must survive the batch.
    ///
    /// `fail_fast` is off by default, so that refusal lands in the batch's
    /// `errors` rather than short-circuiting as `fatal` — and the shell target
    /// (the group) is then never entered. It must still reach the caller as the
    /// message that names the group's members and the exact command to run, so
    /// that `heph run`, which warns about an unentered target only after a
    /// successful run, sees a failed one here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_shell_refusal_survives_a_batch_that_did_not_fail_fast() -> anyhow::Result<()> {
        let h = terminal_harness(vec![
            group_spec("//pkg:g", &["//pkg:a", "//pkg:b"])?,
            leaf_spec("//pkg:a", false)?,
            leaf_spec("//pkg:b", false)?,
        ])?;
        let rs = h.state_with_shell("//pkg:g", false)?;
        let matcher = Matcher::Package(PkgBuf::from("pkg"));

        let batch = Arc::clone(&h.engine)
            .result(rs, &matcher, OutputMatcher::All, &h.opts(false))
            .await?;
        let (_, err) = batch
            .errors
            .into_iter()
            .next()
            .expect("the group frame must report the --shell refusal");
        assert!(
            downcast_chain_ref::<ShellNeedsSingleTarget>(&err).is_some(),
            "the actionable refusal must not be replaced: {err:#}",
        );
        assert!(
            !format!("{err:#}").contains("was not part of it"),
            "err: {err:#}",
        );
        Ok(())
    }

    /// The `Matcher::Addr` leg of `--shell=ADDR`: every target that is not the
    /// shell target runs with no terminal, so a failing one must keep its
    /// process-log tail.
    ///
    /// `classify_failure` drops the tail for interactive targets on the grounds
    /// their output already streamed. Leaving the wrapper in `ResultOptions`
    /// while the chokepoint withholds it from every non-shell frame told it the
    /// opposite of the truth, and the failure box came out empty — the same
    /// regression #225 fixed for group members.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failing_sibling_of_the_shell_target_keeps_its_log_tail() -> anyhow::Result<()> {
        // `root` fails; `lib` is the shell target, so `root` never streamed.
        let mut root = leaf_with_deps_spec("//pkg:root", &["//pkg:lib"])?;
        root.config
            .insert("fail".to_string(), hcore::htvalue::Value::Bool(true));
        let h = terminal_harness(vec![root, leaf_spec("//pkg:lib", false)?])?;
        let rs = h.state_with_shell("//pkg:lib", true)?;
        let addr = hmodel::htaddr::parse_addr("//pkg:root")?;
        let failing = addr.clone();

        Arc::clone(&h.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::All, &h.opts(false))
            .await
            .err()
            .expect("the failing root must fail the run");

        let recorded = rs.get_failure(&failing).expect("failure must be recorded");
        let tail = recorded_tail(&recorded)
            .expect("a target that never streamed keeps its process log tail");
        assert!(tail.text.contains("line12"), "tail: {}", tail.text);
        Ok(())
    }

    /// A terminal wrapper that runs the target and reports `streamed` as
    /// given, as the CLI's tap does from the bytes it wrote.
    fn streaming_wrapper(streamed: bool) -> InteractiveWrapper {
        SArc::new(move |inner: InteractiveInner| {
            Box::pin(async move {
                inner(None, None, None, None).await?;
                Ok(TerminalUse { streamed })
            })
        })
    }

    /// A run that streamed and failed: the slot `execute` fills says so, and
    /// the tail is kept all the same (D6.1). The same run that did not stream
    /// records that it did not.
    #[tokio::test]
    async fn failed_run_records_whether_it_streamed() -> anyhow::Result<()> {
        for streamed in [true, false] {
            let h = terminal_harness(vec![leaf_spec("//pkg:t", true)?])?;
            let rs = h.engine.new_state();
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let opts = ResultOptions {
                interactive: Some(streaming_wrapper(streamed)),
                ..Default::default()
            };

            Arc::clone(&h.engine)
                .result_addr(rs.clone(), &addr, OutputMatcher::All, &opts)
                .await
                .err()
                .expect("the run fails");

            let recorded = rs.get_failure(&addr).expect("failure must be recorded");
            assert_eq!(recorded.streamed, streamed);
            let tail = recorded_tail(&recorded).expect("the tail is always kept");
            assert!(tail.text.contains("line12"), "tail: {}", tail.text);
        }
        Ok(())
    }

    /// D6.1c: the wrapper hears of a failed process while it still holds the
    /// terminal, with the status the record then holds, and that record is
    /// one every renderer leaves out once the run streamed
    /// (`told_streamed`). A run that went fine, then failed past the run,
    /// tells the wrapper nothing, and its record keeps its box.
    #[tokio::test]
    async fn wrapper_hears_of_a_failed_process_before_it_lets_go() -> anyhow::Result<()> {
        for fail_in_run in [true, false] {
            let mut spec = leaf_spec("//pkg:t", fail_in_run)?;
            if !fail_in_run {
                spec.config
                    .insert("badout".to_string(), hcore::htvalue::Value::Bool(true));
            }
            let h = terminal_harness(vec![spec])?;
            let rs = h.engine.new_state();
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let heard: SArc<parking_lot::Mutex<Option<crate::engine::RunEnd>>> = SArc::default();
            let wrapper: InteractiveWrapper = SArc::new({
                let heard = SArc::clone(&heard);
                move |inner: InteractiveInner| {
                    let heard = SArc::clone(&heard);
                    Box::pin(async move {
                        let end = inner(None, None, None, None).await?;
                        *heard.lock() = Some(end);
                        Ok(TerminalUse { streamed: true })
                    })
                }
            });
            let opts = ResultOptions {
                interactive: Some(wrapper),
                ..Default::default()
            };
            Arc::clone(&h.engine)
                .result_addr(rs.clone(), &addr, OutputMatcher::All, &opts)
                .await
                .err()
                .expect("the target fails");

            let end = heard.lock().take().expect("the wrapper ran the target");
            let recorded = rs.get_failure(&addr).expect("failure must be recorded");
            if fail_in_run {
                let told = end.exec_failure.expect("a failed process is told");
                assert_eq!(told.addr.as_deref(), Some("//pkg:t"));
                assert_eq!(
                    told.exit, recorded.record.exit,
                    "the status the record holds"
                );
                assert!(recorded.record.told_streamed(), "{:?}", recorded.record);
            } else {
                assert_eq!(end.exec_failure, None, "the process went fine");
                assert!(recorded.record.streamed, "the run streamed");
                assert!(!recorded.record.told_streamed(), "its box is printed");
            }
        }
        Ok(())
    }

    /// A run that streamed and went fine, then a host path refused before
    /// the entry is written (a failure past the run, on the slot that carries
    /// the sandbox's fate): it records that the run streamed.
    #[tokio::test]
    async fn failure_past_a_streamed_run_records_streamed() -> anyhow::Result<()> {
        for streamed in [true, false] {
            let mut spec = leaf_spec("//pkg:t", false)?;
            spec.config
                .insert("badout".to_string(), hcore::htvalue::Value::Bool(true));
            let h = terminal_harness(vec![spec])?;
            let rs = h.engine.new_state();
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let opts = ResultOptions {
                interactive: Some(streaming_wrapper(streamed)),
                ..Default::default()
            };

            let err = Arc::clone(&h.engine)
                .result_addr(rs.clone(), &addr, OutputMatcher::All, &opts)
                .await
                .err()
                .expect("an artifact that does not exist cannot be read");

            assert_eq!(h.runs.load(Ordering::SeqCst), 1, "the run itself went fine");
            let recorded = rs.get_failure(&addr).expect("failure must be recorded");
            let msg = &recorded.record.diagnostic.message;
            assert!(
                msg.contains("declares host path") && !msg.contains("cache_locally"),
                "a failure past the run: {msg} ({err:#})",
            );
            assert_eq!(recorded.streamed, streamed, "{msg}");
        }
        Ok(())
    }

    /// A run that streamed and went fine, then a cache store that failed
    /// (D6.1c, "a later step failed"): the failure records that the run
    /// streamed. The same run that did not stream records that it did not.
    /// Either way the failure is not "kept" (no slot on its chain), so
    /// whether it is a stop under a cancel cannot depend on a TTY.
    #[tokio::test]
    async fn cache_store_failure_after_a_streamed_run_records_streamed() -> anyhow::Result<()> {
        for streamed in [true, false] {
            let mut spec = leaf_spec("//pkg:t", false)?;
            spec.config
                .insert("dup".to_string(), hcore::htvalue::Value::Bool(true));
            let h = terminal_harness(vec![spec])?;
            let rs = h.engine.new_state();
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let opts = ResultOptions {
                interactive: Some(streaming_wrapper(streamed)),
                ..Default::default()
            };

            let err = Arc::clone(&h.engine)
                .result_addr(rs.clone(), &addr, OutputMatcher::All, &opts)
                .await
                .err()
                .expect("the cache store refuses two artifacts of one name");

            assert_eq!(h.runs.load(Ordering::SeqCst), 1, "the run itself went fine");
            let recorded = rs.get_failure(&addr).expect("failure must be recorded");
            let msg = &recorded.record.diagnostic.message;
            assert!(
                msg.contains("cache_locally") && msg.contains("duplicate cache entry name"),
                "a cache-store failure: {msg} ({err:#})",
            );
            assert_eq!(recorded.streamed, streamed, "{msg}");
            let detail = crate::engine::event::ErrorDetail::from_error(&err);
            assert_eq!(detail.streamed, streamed, "{msg}");
            assert!(!detail.kept, "no slot on a store failure: {msg}");
        }
        Ok(())
    }

    /// U6, D6.1c "execution went fine, then a later step failed": a run that
    /// streamed, then a cache store that refused its artifacts (`dup`), or a
    /// declared host path that does not exist (`badout`, the missing-output
    /// case). The wrapper is told of no failed process, so it prints no
    /// one-liner; the record is a streamed one past the run, which every
    /// renderer boxes (`told_streamed` false) with the pointer in place of
    /// the log (`log_rows_follow_the_slot`, `ci_view_told_streamed_no_box_but_counted`,
    /// `gather_drops_told_streamed_keeps_after_run`).
    #[tokio::test]
    async fn streamed_then_cache_store_fails_box_without_log() -> anyhow::Result<()> {
        for flag in ["dup", "badout"] {
            let mut spec = leaf_spec("//pkg:t", false)?;
            spec.config
                .insert(flag.to_string(), hcore::htvalue::Value::Bool(true));
            let h = terminal_harness(vec![spec])?;
            let rs = h.engine.new_state();
            let addr = hmodel::htaddr::parse_addr("//pkg:t")?;
            let heard: SArc<parking_lot::Mutex<Option<crate::engine::RunEnd>>> = SArc::default();
            let wrapper: InteractiveWrapper = SArc::new({
                let heard = SArc::clone(&heard);
                move |inner: InteractiveInner| {
                    let heard = SArc::clone(&heard);
                    Box::pin(async move {
                        let end = inner(None, None, None, None).await?;
                        *heard.lock() = Some(end);
                        Ok(TerminalUse { streamed: true })
                    })
                }
            });
            let opts = ResultOptions {
                interactive: Some(wrapper),
                ..Default::default()
            };
            Arc::clone(&h.engine)
                .result_addr(rs.clone(), &addr, OutputMatcher::All, &opts)
                .await
                .err()
                .expect("a later step fails");

            let end = heard.lock().take().expect("the wrapper ran the target");
            assert_eq!(end.exec_failure, None, "{flag}: the process went fine");
            let rec = &rs.get_failure(&addr).expect("failure recorded").record;
            assert!(rec.streamed, "{flag}: the run streamed");
            assert_eq!(rec.failed_in, hcore::failure::FailedIn::AfterRun, "{flag}");
            assert!(!rec.told_streamed(), "{flag}: its box is printed");
            assert!(!rec.cancelled, "{flag}");
        }
        Ok(())
    }

    /// CQ-3: under fail-fast, a sibling fails while a run is in progress. The
    /// stopped run reports its stop as a failure of its own (a signal), and
    /// it is a stop all the same: its wrapper hears of no failed process (no
    /// `✗ … exit status` line while it holds the terminal), and nothing is
    /// kept for it. The run holds the terminal as `--shell=//pkg:wait` gives
    /// it, the one way a target that is not the sole selection gets one.
    /// Both shapes of the stop:
    ///
    /// - siblings of one selection (`root`): the request's token is
    ///   cancelled, and the run is reported as stopped while running;
    /// - two deps of one target (`dep`): the failing dep's error drops the
    ///   other's caller, and its execute is abandoned with the request's
    ///   token untouched. The line used to read the request's token alone, so
    ///   this run was told as a failure while the keep judged it a stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fail_fast_stopped_run_tells_no_line_and_is_a_stop() -> anyhow::Result<()> {
        for shape in ["root", "dep"] {
            let mut bad = leaf_spec("//pkg:bad", false)?;
            bad.config
                .insert("fail_late".to_string(), hcore::htvalue::Value::Bool(true));
            let mut wait = leaf_spec("//pkg:wait", false)?;
            wait.config
                .insert("wait".to_string(), hcore::htvalue::Value::Bool(true));
            let mut targets = vec![bad, wait];
            if shape == "dep" {
                targets.push(leaf_with_deps_spec(
                    "//top:t",
                    &["//pkg:bad", "//pkg:wait"],
                )?);
            }
            let h = terminal_harness(targets)?;
            let heard: SArc<parking_lot::Mutex<Vec<crate::engine::RunEnd>>> = SArc::default();
            let wrapper: InteractiveWrapper = SArc::new({
                let heard = SArc::clone(&heard);
                move |inner: InteractiveInner| {
                    let heard = SArc::clone(&heard);
                    Box::pin(async move {
                        let end = inner(None, None, None, None).await?;
                        heard.lock().push(end);
                        Ok(TerminalUse { streamed: true })
                    })
                }
            });
            let wait_addr = hmodel::htaddr::parse_addr("//pkg:wait")?;
            let rs = h.state_with(
                ShellTarget {
                    addr: wait_addr.clone(),
                    terminal: Some(wrapper),
                },
                true,
            );
            let opts = ResultOptions::default();
            let res = if shape == "root" {
                Arc::clone(&h.engine)
                    .result(
                        rs.clone(),
                        &Matcher::Package(PkgBuf::from("pkg")),
                        OutputMatcher::All,
                        &opts,
                    )
                    .await
                    .map(drop)
            } else {
                Arc::clone(&h.engine)
                    .result_addr(
                        rs.clone(),
                        &hmodel::htaddr::parse_addr("//top:t")?,
                        OutputMatcher::All,
                        &opts,
                    )
                    .await
                    .map(drop)
            };
            assert!(res.is_err(), "{shape}: the build fails");
            assert!(
                !h.never_stopped.load(Ordering::SeqCst),
                "{shape}: the run was never told to stop",
            );

            // An abandoned run goes on on its own task until it hears the
            // stop: wait for it to come back to its wrapper.
            let started = std::time::Instant::now();
            while heard.lock().is_empty() {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "{shape}: the stopped run never came back to its wrapper"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Again now it is back: a run that went on on its own task and
            // gave up at 20s, never told to stop, came back too.
            assert!(
                !h.never_stopped.load(Ordering::SeqCst),
                "{shape}: the run was never told to stop",
            );
            let end = heard.lock().pop().expect("heard");
            assert_eq!(
                end.exec_failure, None,
                "{shape}: a stopped run is not told as a failed process",
            );
            assert!(
                rs.get_failure(&wait_addr).is_none(),
                "{shape}: nothing is kept for a stop",
            );
            assert!(
                rs.get_failure(&hmodel::htaddr::parse_addr("//pkg:bad")?)
                    .is_some(),
                "{shape}: the sibling's failure is what stopped it",
            );
            if shape == "root" {
                assert!(rs.was_cancelled("//pkg:wait"), "reported as stopped");
                let stopped = rs.fail_fast_stopped().expect("fail-fast stopped a run");
                assert_eq!(stopped.running, vec!["//pkg:wait".to_string()]);
            }
        }
        Ok(())
    }

    /// `--shell=ADDR` with no terminal to hand over is refused, not quietly
    /// downgraded to a plain build. The bare form has had this guard since it
    /// existed; the addressed form carries its terminal on the request, so it
    /// needs its own.
    #[tokio::test]
    async fn shell_target_without_a_terminal_is_refused() -> anyhow::Result<()> {
        let h = terminal_harness(vec![leaf_spec("//pkg:a", false)?])?;
        let rs = h.state_with(
            ShellTarget {
                addr: hmodel::htaddr::parse_addr("//pkg:a")?,
                terminal: None,
            },
            true,
        );
        let addr = hmodel::htaddr::parse_addr("//pkg:a")?;

        let err = Arc::clone(&h.engine)
            .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
            .await
            .err()
            .expect("--shell= without a terminal must fail");
        let typed = downcast_chain_ref::<ShellNeedsSingleTarget>(&err)
            .expect("must be the typed shell error, not a bare anyhow string");
        assert!(
            matches!(typed, ShellNeedsSingleTarget::NotInteractive { addr } if addr.format() == "//pkg:a"),
            "the error must carry the addr that was refused: {err:#}"
        );
        assert_eq!(h.runs.load(Ordering::SeqCst), 0, "nothing may run");
        Ok(())
    }

    /// A timeout stops the run as a signal does: whatever exit the process
    /// reported after it was cancelled, nothing is written back, and nothing
    /// is reported as written.
    #[tokio::test]
    async fn a_timed_out_run_writes_nothing_back() -> anyhow::Result<()> {
        let (root, engine, def, err) = failed_in_place_run()?;
        let err = err.context(crate::engine::run_timeout::TimedOutError {
            addr: def.target.addr.clone(),
            timeout: hplugin::driver::Timeout::new(Duration::from_secs(1))?,
            abandoned_after: None,
        });
        let got = engine
            .materialize_codegen_on_failure(&engine.new_state(), &def, false, &err)
            .await;
        assert_eq!(got.fixes, None, "{got:?}");
        assert!(got.error.is_none(), "{got:?}");
        assert!(!root.path().join("pkg/a.go").exists(), "nothing written");
        Ok(())
    }

    // ─── Forced selector runs (`Selection`) ──────────────────────────────────

    mod forced_selection {
        use super::*;

        /// How [`shaped_engine`] reshapes the static provider, spelled as
        /// strings: packages it resolves but never lists (`hidden`), targets it
        /// resolves but never lists inside a listed package (`unlisted`), a
        /// `get` that builds another target first (`builds`), and a package
        /// listing that fails (`fail_listing`). See
        /// [`Faults`](crate::engine::fault_provider::Faults).
        #[derive(Default)]
        pub(super) struct Shape<'a> {
            pub(super) hidden: &'a [&'a str],
            pub(super) unlisted: &'a [&'a str],
            pub(super) builds: Option<(&'a str, &'a str)>,
            pub(super) fail_listing: bool,
        }

        /// Engine over a [`FaultProvider`](crate::engine::fault_provider::FaultProvider)
        /// shaped by `shape` and the bash driver, plus the provider's
        /// `list_packages` counter. Hold the `TempDir` for the test.
        pub(super) fn shaped_engine(
            targets: Vec<pluginstatictarget::Target>,
            shape: Shape<'_>,
        ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir, SArc<AtomicUsize>)> {
            let root = tempdir()?;
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root.path())
            })?;
            engine.register_managed_driver(|_| {
                Box::new(hplugin_exec::pluginexec::Driver::new_bash())
            })?;
            let builds = match shape.builds {
                Some((target, through)) => vec![(
                    hmodel::htaddr::parse_addr(target)?,
                    hmodel::htaddr::parse_addr(through)?,
                )],
                None => vec![],
            };
            let faults = crate::engine::fault_provider::Faults {
                hidden_packages: shape.hidden.iter().map(|s| (*s).to_string()).collect(),
                unlisted: shape
                    .unlisted
                    .iter()
                    .map(|a| hmodel::htaddr::parse_addr(a))
                    .collect::<anyhow::Result<_>>()?,
                // A `get` that builds first is go resolving through `_golist`,
                // and these tests are about what that resolve touches. A label
                // walk only reaches it when the listing leaves labels unknown.
                facts_unknown: shape.builds.is_some(),
                builds,
                fail_list_packages: shape.fail_listing,
                ..Default::default()
            };
            let provider = crate::engine::fault_provider::FaultProvider::new(targets, faults)?;
            let calls = provider.list_packages_calls();
            engine.register_provider(move |_| Box::new(provider))?;
            Ok((Arc::new(engine), root, calls))
        }

        /// An output-writing bash target carrying `labels`, so a dependent's
        /// `hashin` reads its `hashout`.
        pub(super) fn labelled(
            addr: &str,
            labels: &[&str],
            deps: &[&str],
        ) -> pluginstatictarget::Target {
            pluginstatictarget::Target {
                labels: labels.iter().map(|s| (*s).to_string()).collect(),
                ..out_target_with_deps(addr, deps)
            }
        }

        /// [`labelled`], but its output differs on every execution, so a
        /// dependent's `hashin` moves exactly when this one re-executes.
        fn fresh(addr: &str, labels: &[&str], deps: &[&str]) -> pluginstatictarget::Target {
            pluginstatictarget::Target {
                run: Some("echo $RANDOM$RANDOM$$ > $OUT".to_string()),
                ..labelled(addr, labels, deps)
            }
        }

        /// Build `addr` and its graph into the cache, then let go of the
        /// request and the result: a riding read guard kept alive across a
        /// forced run would block its write lock.
        async fn warm(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
            let addr = hmodel::htaddr::parse_addr(addr)?;
            let rs = engine.new_state();
            drop(
                Arc::clone(engine)
                    .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                    .await?,
            );
            Ok(())
        }

        /// `heph r <matcher>` with `opts`, collecting every event the request
        /// emitted.
        async fn run_selection(
            engine: &Arc<Engine>,
            matcher: &Matcher,
            opts: &ResultOptions,
        ) -> (anyhow::Result<BatchResult>, Vec<BuildEvent>) {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(false, Some(tx));
            let res = Arc::clone(engine)
                .result(rs.clone(), matcher, OutputMatcher::All, opts)
                .await;
            drop(rs);
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
            (res, events)
        }

        fn forced() -> ResultOptions {
            ResultOptions {
                force: true,
                ..Default::default()
            }
        }

        fn label(l: &str) -> Matcher {
            Matcher::Label(l.to_string())
        }

        /// `heph r x //... --force` in miniature. `//a:probe`'s `get` builds
        /// `//c:c`, which depends on `//x:d` (label `x`). The walk reaches `d`
        /// first as `c`'s dependency, while resolving `probe`'s spec for the
        /// label check, and only afterwards as a match. That first touch is
        /// unforced, and it used to settle `d`'s per-addr cell from cache, so
        /// the forced top-level call found nothing left to run.
        #[tokio::test]
        async fn force_reaches_a_selected_target_first_resolved_as_a_dependency()
        -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:probe", &[], &[]),
                    labelled("//c:c", &[], &["//x:d"]),
                    fresh("//x:d", &["x"], &[]),
                ],
                Shape {
                    builds: Some(("//a:probe", "//c:c")),
                    ..Default::default()
                },
            )?;
            warm(&engine, "//c:c").await?;

            let (res, events) = run_selection(&engine, &label("x"), &forced()).await;
            let batch = res?;
            assert!(batch.errors.is_empty(), "{:?}", batch.errors);
            assert_eq!(
                executions(&events, "//x:d"),
                1,
                "d is selected: forced on its first touch, as c's dependency, and not again \
                 as a match: {events:?}"
            );
            assert_eq!(
                executions(&events, "//c:c"),
                1,
                "c must rebuild on d's fresh output, not consume the cached one: {events:?}"
            );
            Ok(())
        }

        /// `--no-scratch` implies force and has the same first-caller shape, so
        /// it rides the same selection.
        #[tokio::test]
        async fn no_scratch_reaches_a_selected_target_first_resolved_as_a_dependency()
        -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:probe", &[], &[]),
                    labelled("//c:c", &[], &["//x:d"]),
                    fresh("//x:d", &["x"], &[]),
                ],
                Shape {
                    builds: Some(("//a:probe", "//c:c")),
                    ..Default::default()
                },
            )?;
            warm(&engine, "//c:c").await?;

            let opts = ResultOptions {
                no_scratch: true,
                ..Default::default()
            };
            let (res, events) = run_selection(&engine, &label("x"), &opts).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//x:d"), 1, "{events:?}");
            Ok(())
        }

        /// Force is not deep: a dependency the selector does not match still
        /// comes from cache.
        #[tokio::test]
        async fn an_unselected_dependency_still_comes_from_cache() -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//x:d", &["x"], &["//e:e"]),
                    labelled("//e:e", &[], &[]),
                ],
                Shape::default(),
            )?;
            warm(&engine, "//x:d").await?;

            let (res, events) = run_selection(&engine, &label("x"), &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//x:d"), 1, "{events:?}");
            assert_eq!(
                executions(&events, "//e:e"),
                0,
                "e is not selected, so it must stay a cache hit: {events:?}"
            );
            Ok(())
        }

        /// `//...` matches every address by prefix, including ones the walk
        /// never lists. Only a package the walk enumerates is in the selection.
        #[tokio::test]
        async fn force_skips_packages_the_selector_cannot_enumerate() -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:a", &[], &["//hidden:h"]),
                    labelled("//hidden:h", &[], &[]),
                ],
                Shape {
                    hidden: &["hidden"],
                    ..Default::default()
                },
            )?;
            warm(&engine, "//a:a").await?;

            let all = Matcher::PackagePrefix(PkgBuf::from(""));
            let (res, events) = run_selection(&engine, &all, &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//a:a"), 1, "{events:?}");
            assert_eq!(
                executions(&events, "//hidden:h"),
                0,
                "h's package is never listed, so `//...` does not select it: {events:?}"
            );
            Ok(())
        }

        /// Two selected targets, one depending on the other: whichever path
        /// reaches the dependency first, it runs once.
        #[tokio::test]
        async fn forced_target_that_is_a_dependency_of_another_forced_target_runs_once()
        -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:a", &["x"], &["//b:b"]),
                    labelled("//b:b", &["x"], &[]),
                ],
                Shape::default(),
            )?;
            warm(&engine, "//a:a").await?;

            let (res, events) = run_selection(&engine, &label("x"), &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//a:a"), 1, "{events:?}");
            assert_eq!(executions(&events, "//b:b"), 1, "{events:?}");
            Ok(())
        }

        /// Force does not cascade upward: a selected dependency whose output
        /// comes out the same leaves its unselected dependents cache hits.
        #[tokio::test]
        async fn a_forced_dependency_with_stable_output_does_not_rebuild_its_dependents()
        -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:probe", &[], &[]),
                    labelled("//c:c", &[], &["//x:d"]),
                    labelled("//x:d", &["x"], &[]),
                ],
                Shape {
                    builds: Some(("//a:probe", "//c:c")),
                    ..Default::default()
                },
            )?;
            warm(&engine, "//c:c").await?;

            let (res, events) = run_selection(&engine, &label("x"), &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//x:d"), 1, "{events:?}");
            assert_eq!(
                executions(&events, "//c:c"),
                0,
                "d's hashout did not move, so c's key did not either: {events:?}"
            );
            Ok(())
        }

        /// The selection is per package, not per listed target: inside a
        /// package the walk lists, a matched target the provider resolves but
        /// does not list is forced too (go's `_lint-analyze`, `_go_mod`). A
        /// deliberate choice — see `Selection`.
        #[tokio::test]
        async fn force_reaches_unlisted_targets_in_listed_packages() -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:top", &[], &["//a:_internal"]),
                    labelled("//a:_internal", &[], &[]),
                ],
                Shape {
                    unlisted: &["//a:_internal"],
                    ..Default::default()
                },
            )?;
            warm(&engine, "//a:top").await?;

            let all = Matcher::PackagePrefix(PkgBuf::from(""));
            let (res, events) = run_selection(&engine, &all, &forced()).await;
            let batch = res?;
            assert_eq!(
                batch.ok.len(),
                1,
                "only //a:top is listed, so only it matched"
            );
            assert_eq!(executions(&events, "//a:_internal"), 1, "{events:?}");
            Ok(())
        }

        /// A forced run of a cacheable dependency rewrites its durable entry,
        /// and its dependents fold that output's hashout into their own keys.
        /// It keeps a riding read for as long as its artifacts live, like any
        /// cache hit, so another process forcing the same addr cannot rename
        /// different bytes over the ones the dependents are reading — and lets
        /// it go when they drop, though the request lives on.
        #[tokio::test]
        async fn a_forced_target_keeps_a_read_lock_while_its_artifacts_live() -> anyhow::Result<()>
        {
            let (engine, _root, _) =
                shaped_engine(vec![labelled("//x:d", &["x"], &[])], Shape::default())?;
            warm(&engine, "//x:d").await?;

            let rs = engine.new_state();
            let batch = Arc::clone(&engine)
                .result(rs.clone(), &label("x"), OutputMatcher::All, &forced())
                .await?;
            assert_eq!(batch.ok.len(), 1);
            let d = hmodel::htaddr::parse_addr("//x:d")?;
            let hashin = Arc::clone(&engine).meta(rs.clone(), &d).await?.hashin;
            assert!(
                engine.result_lock().try_write(&d, &hashin)?.is_none(),
                "a forced target was released with no riding read"
            );
            drop(batch);
            assert!(
                engine.result_lock().try_write(&d, &hashin)?.is_some(),
                "the request kept the read after the artifacts were dropped"
            );
            drop(rs);
            Ok(())
        }

        /// A `mem_result` computation that completes but is never claimed — a
        /// fail-fast sibling dropped between its resolution and its claim —
        /// must not pin the revision for the rest of the request. The memoized
        /// value carries no strong read (neither does the `mem_locked_result`
        /// cell behind it): only the hand-off beside it does, and that dies
        /// with the caller. A later claim re-acquires, revalidates, and serves.
        #[tokio::test]
        async fn an_unclaimed_result_holds_no_read_lock() -> anyhow::Result<()> {
            let (engine, _root, _) =
                shaped_engine(vec![labelled("//x:d", &["x"], &[])], Shape::default())?;
            warm(&engine, "//x:d").await?;

            let rs = engine.new_state();
            let d = hmodel::htaddr::parse_addr("//x:d")?;
            let hashin = Arc::clone(&engine).meta(rs.clone(), &d).await?.hashin;
            let (memo, handed) = Arc::clone(&engine)
                .inner_result_addr(
                    rs.clone(),
                    &d,
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await?;
            assert!(handed.is_some(), "the creator must be handed the read");
            assert!(
                engine.result_lock().try_write(&d, &hashin)?.is_none(),
                "the hand-off must keep the revision read-locked"
            );

            drop(handed);
            assert!(
                engine.result_lock().try_write(&d, &hashin)?.is_some(),
                "an unclaimed memoized result pinned the revision"
            );

            let claimed = memo.claim(&engine, &rs, None).await?;
            assert!(!claimed.artifacts.is_empty());
            assert!(
                engine.result_lock().try_write(&d, &hashin)?.is_none(),
                "a late claim must re-acquire the read"
            );
            drop(claimed);
            assert!(engine.result_lock().try_write(&d, &hashin)?.is_some());
            drop((memo, rs));
            Ok(())
        }

        /// Smoke test for the forced read lock around in_place write-back: a
        /// forced in_place target over a selected, cacheable dependency, both
        /// now riding reads, still writes the tree back and completes. (The
        /// write-back guard itself resolves only `@heph/fs` addrs on its
        /// hash-only request, and a forced run stores no fixpoint, so neither
        /// nested request reaches the dependency today; this pins that the
        /// combination stays deadlock-free if one ever does.)
        #[tokio::test]
        async fn an_in_place_target_over_a_forced_dependency_completes() -> anyhow::Result<()> {
            let (engine, root) = engine_with_home_fs(vec![
                codegen_run_target_with_deps(
                    "//pkg:fmt",
                    "in_place",
                    &["in.txt"],
                    "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
                    &["//pkg:dep"],
                ),
                out_target("//pkg:dep"),
            ])?;
            let pkg_dir = root.path().join("pkg");
            std::fs::create_dir_all(&pkg_dir)?;
            std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

            let pkg = Matcher::Package(PkgBuf::from("pkg"));
            let (res, events) = tokio::time::timeout(
                Duration::from_secs(60),
                run_selection(&engine, &pkg, &forced()),
            )
            .await
            .expect("the nested hash-only request deadlocked against the forced read");
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//pkg:dep"), 1, "{events:?}");
            assert_eq!(executions(&events, "//pkg:fmt"), 1, "{events:?}");
            assert_eq!(std::fs::read(pkg_dir.join("in.txt"))?, b"HELLO\n");
            Ok(())
        }

        /// A forced in_place target writes the tree back but registers no
        /// fixpoint revision: the fixpoint check reads the same effective
        /// `force` the per-addr cell executed with.
        #[tokio::test]
        async fn a_forced_in_place_target_stores_no_fixpoint() -> anyhow::Result<()> {
            let (engine, root) = engine_with_home_fs(vec![codegen_run_target(
                "//pkg:fmt",
                "in_place",
                &["in.txt"],
                "printf '%s\\n' \"$(tr a-z A-Z < in.txt)\" > in.txt.tmp && mv in.txt.tmp in.txt",
            )])?;
            let pkg_dir = root.path().join("pkg");
            std::fs::create_dir_all(&pkg_dir)?;
            std::fs::write(pkg_dir.join("in.txt"), b"hello")?;

            let pkg = Matcher::Package(PkgBuf::from("pkg"));
            let (res, events) = run_selection(&engine, &pkg, &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(executions(&events, "//pkg:fmt"), 1, "{events:?}");
            assert_eq!(std::fs::read(pkg_dir.join("in.txt"))?, b"HELLO\n");

            // The tree now hashes to what a fixpoint would be keyed on. Only a
            // stored fixpoint could make this unforced run a hit.
            let addr = hmodel::htaddr::parse_addr("//pkg:fmt")?;
            let (second, ev2) = resolve_collecting_events(&engine, &addr).await;
            second?;
            assert_eq!(
                executions(&ev2, "//pkg:fmt"),
                1,
                "a forced run stored a fixpoint revision: {ev2:?}"
            );
            Ok(())
        }

        /// The deadlock-freedom argument in `resolve_locked_inner`'s forced
        /// branch rests on this: a hash-only request is its own request data,
        /// inherits no selection, and refuses one. If a selection ever reached
        /// one, a forced cacheable dependency would take the write lock under
        /// the outer request's riding read and hang.
        #[tokio::test]
        async fn hash_only_state_never_carries_the_selector() -> anyhow::Result<()> {
            let (engine, _root, _) =
                shaped_engine(vec![labelled("//x:d", &["x"], &[])], Shape::default())?;
            let rs = engine.new_state();
            engine.install_selection(&rs, &label("x"), &forced()).await;
            assert!(rs.selection().is_some());

            let nested = engine.new_hash_only_state(
                hmodel::htaddr::parse_addr("//x:d")?,
                rs.listed_facts_trust(),
            );
            assert!(nested.selection().is_none(), "inherited a selection");
            engine
                .install_selection(&nested, &label("x"), &forced())
                .await;
            assert!(nested.selection().is_none(), "accepted a selection");
            Ok(())
        }

        /// An unforced selector run installs nothing and adds no work: the
        /// whole warm graph stays cache hits.
        #[tokio::test]
        async fn an_unforced_selector_run_installs_nothing_and_executes_nothing()
        -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![
                    labelled("//a:probe", &[], &[]),
                    labelled("//c:c", &[], &["//x:d"]),
                    labelled("//x:d", &["x"], &[]),
                ],
                Shape {
                    builds: Some(("//a:probe", "//c:c")),
                    ..Default::default()
                },
            )?;
            warm(&engine, "//c:c").await?;

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(false, Some(tx));
            let batch = Arc::clone(&engine)
                .result(
                    rs.clone(),
                    &label("x"),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await?;
            assert_eq!(batch.ok.len(), 1);
            assert!(rs.selection().is_none());
            drop((batch, rs));
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
            assert_eq!(
                count_kind(&events, |e| matches!(
                    e,
                    BuildEventKind::ExecuteStart { .. }
                )),
                0,
                "{events:?}"
            );
            Ok(())
        }

        /// A provider whose listing fails contributes no packages to the
        /// selection, and the walk then fails on the very same memoized cell —
        /// a forced run never succeeds unforced for that provider's targets.
        #[tokio::test]
        async fn a_failed_listing_under_force_fails_the_run_from_the_same_cell()
        -> anyhow::Result<()> {
            let (engine, _root, calls) = shaped_engine(
                vec![labelled("//x:d", &["x"], &[])],
                Shape {
                    fail_listing: true,
                    ..Default::default()
                },
            )?;
            let (res, _) = run_selection(&engine, &label("x"), &forced()).await;
            let Err(err) = res else {
                panic!("a failed listing must fail the walk");
            };
            assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "install and walk share one cell"
            );
            Ok(())
        }

        /// `Selection::selects` is a second copy of the walk's matching ladder.
        /// Over every candidate the walk lists, the two must pick the same set,
        /// or a top-level target and the same target reached as a dependency
        /// would disagree about force again.
        #[tokio::test]
        async fn the_selection_agrees_with_the_walk() -> anyhow::Result<()> {
            let targets = vec![
                labelled("//a:one", &["x"], &[]),
                labelled("//a:two", &[], &[]),
                labelled("//a/b:three", &["x", "y"], &[]),
                labelled("//c:four", &["y"], &[]),
            ];
            let all: Vec<Addr> = targets
                .iter()
                .map(|t| hmodel::htaddr::parse_addr(&t.addr))
                .collect::<anyhow::Result<_>>()?;
            let (engine, _root, _) = shaped_engine(targets, Shape::default())?;
            let root = Matcher::PackagePrefix(PkgBuf::from(""));
            let matchers = [
                label("x"),
                Matcher::And(vec![label("y"), root.clone()]),
                Matcher::Or(vec![Matcher::Package(PkgBuf::from("a")), label("y")]),
                Matcher::And(vec![Matcher::Not(Box::new(label("x"))), root.clone()]),
                Matcher::PackagePrefix(PkgBuf::from("a")),
                Matcher::Addr(hmodel::htaddr::parse_addr("//c:four")?),
            ];
            for m in &matchers {
                let rs = engine.new_state();
                engine.install_selection(&rs, m, &forced()).await;
                let walked: std::collections::BTreeSet<String> = Arc::clone(&engine)
                    .query(rs.clone(), m, Discovery::Complete)
                    .map_ok(|a| a.format())
                    .try_collect()
                    .await?;
                let sel = rs.selection().expect("installed");
                let mut selected = std::collections::BTreeSet::new();
                for addr in &all {
                    let spec = Arc::clone(&engine).get_spec(rs.clone(), addr).await?;
                    let def = Arc::clone(&engine).get_def(rs.clone(), addr).await?;
                    if sel.selects(addr, &spec, &def.target_def) {
                        selected.insert(addr.format());
                    }
                }
                assert_eq!(walked, selected, "{}", hmodel::htquery::format(m));
            }
            Ok(())
        }

        /// The selection reads the walk's own memoized package lists.
        #[tokio::test]
        async fn package_lists_are_read_once_per_request() -> anyhow::Result<()> {
            let (engine, _root, calls) = shaped_engine(
                vec![
                    labelled("//a:probe", &[], &[]),
                    labelled("//c:c", &[], &["//x:d"]),
                    labelled("//x:d", &["x"], &[]),
                ],
                Shape {
                    builds: Some(("//a:probe", "//c:c")),
                    ..Default::default()
                },
            )?;
            let m = Matcher::And(vec![label("x"), Matcher::PackagePrefix(PkgBuf::from(""))]);
            let (res, _) = run_selection(&engine, &m, &forced()).await;
            assert!(res?.errors.is_empty());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            Ok(())
        }
    }

    // ─── Keep-going discovery: what stays complete ───────────────────────────

    mod keep_going {
        use super::forced_selection::{Shape, labelled, shaped_engine};
        use super::*;

        /// The nested walk behind query targets has no keep-going mode, by
        /// type: its output becomes `pluginquery`'s deps and reaches a def hash.
        /// A top-level walk on the same request skips the candidate; the nested
        /// one still fails on it.
        #[tokio::test]
        async fn provider_executor_query_stays_complete() -> anyhow::Result<()> {
            let engine = engine_with_failing(
                "//pkg:bad",
                FailKind::Typed,
                vec![
                    static_target("//pkg:bad", &["x"], &[]),
                    static_target("//pkg:good", &["x"], &[]),
                ],
            )?;
            let rs = engine.new_state();
            let x = Matcher::Label("x".to_string());

            // `query_spec`, not `query`: the listing carries labels, so `query`
            // trusts it and never resolves `bad`; `query_spec` resolves each
            // match, and that is where a top-level walk skips it.
            let gaps = crate::engine::Gaps::new("label(x)");
            let top: Vec<String> = SArc::clone(&engine)
                .query_spec(rs.clone(), &x, Discovery::KeepGoing(gaps.clone()))
                .map_ok(|s| s.spec.addr.format())
                .try_collect()
                .await?;
            assert_eq!(top, ["//pkg:good"]);
            assert!(!gaps.is_empty());

            let executor = EngineProviderExecutor::new(SArc::downgrade(&engine), SArc::clone(&rs));
            let nested = executor.query(&x, &[]).await;
            assert!(
                nested.is_err(),
                "a query target must never hash a partial set"
            );
            Ok(())
        }

        /// A provider whose package listing fails is skipped by a keep-going
        /// walk, and is still an `Err` for `states_under` on the same request:
        /// the walk never writes a short list into the memoized cells, and go's
        /// `list` reaches a def hash through what `states_under` returns.
        #[tokio::test]
        async fn states_under_stays_complete_under_a_keep_going_walk() -> anyhow::Result<()> {
            let (engine, _root, _) = shaped_engine(
                vec![labelled("//a:a", &[], &[])],
                Shape {
                    fail_listing: true,
                    ..Default::default()
                },
            )?;
            let rs = engine.new_state();
            let all = Matcher::PackagePrefix(PkgBuf::from(""));
            let gaps = crate::engine::Gaps::new("//...");
            let _: Vec<Addr> = SArc::clone(&engine)
                .query(rs.clone(), &all, Discovery::KeepGoing(gaps.clone()))
                .try_collect()
                .await?;
            assert!(!gaps.is_empty(), "the walk recorded the failed listing");

            let states = states_under_of(&engine, &rs)
                .states_under(&PkgBuf::from(""))
                .await;
            assert!(states.is_err(), "states_under answered with a partial set");
            Ok(())
        }
    }
}

/// The contended-miss loop (D1, N10): each arm, and that the whole wait is
/// announced once whichever arm it spends its time in.
#[cfg(test)]
mod contend_tests {
    use super::*;
    use crate::engine::event::BuildEventKind;
    use hcore::hasync::StdCancellationToken;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct Rec {
        seen: parking_lot::Mutex<Vec<BuildEventKind>>,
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

    fn recording_engine(root: &std::path::Path) -> (Arc<Engine>, Arc<Rec>) {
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

    /// The winner failed: its build ends (the gateway frees), the re-probe
    /// still misses, and this caller takes the write lock and builds.
    #[tokio::test]
    async fn contended_miss_wins_when_the_winner_failed() {
        let (tries, probes) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let ct = StdCancellationToken::new();
        let out = contend_for_write(
            || {
                tries.fetch_add(1, Ordering::SeqCst);
                Ok(Some("write"))
            },
            || async { anyhow::Ok(()) },
            || async {
                probes.fetch_add(1, Ordering::SeqCst);
                anyhow::Ok(None::<()>)
            },
            &ct,
        )
        .await
        .expect("contend");
        assert!(matches!(out, Contended::Won("write")));
        assert_eq!(probes.load(Ordering::SeqCst), 1, "re-probed once");
        assert_eq!(tries.load(Ordering::SeqCst), 1, "then took the lock");
    }

    /// Someone built it meanwhile: the late hit is shared, and the write lock
    /// is never tried.
    #[tokio::test]
    async fn contended_miss_shares_a_late_hit() {
        let tries = AtomicUsize::new(0);
        let ct = StdCancellationToken::new();
        let out = contend_for_write(
            || {
                tries.fetch_add(1, Ordering::SeqCst);
                Ok(Some(()))
            },
            || async { anyhow::Ok(()) },
            || async { anyhow::Ok(Some("hit")) },
            &ct,
        )
        .await
        .expect("contend");
        assert!(matches!(out, Contended::Hit("hit")));
        assert_eq!(tries.load(Ordering::SeqCst), 0);
    }

    /// The backoff arm: the write lock stays taken (a passing prober's read)
    /// for a few rounds, the caller backs off between them — growing, and
    /// jittered — and wins once it frees.
    #[tokio::test]
    async fn contended_miss_backs_off_until_free() {
        let (tries, gateways) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let ct = StdCancellationToken::new();
        let started = std::time::Instant::now();
        let out = contend_for_write(
            || Ok((tries.fetch_add(1, Ordering::SeqCst) >= 3).then_some("write")),
            || async {
                gateways.fetch_add(1, Ordering::SeqCst);
                anyhow::Ok(())
            },
            || async { anyhow::Ok(None::<()>) },
            &ct,
        )
        .await
        .expect("contend");
        assert!(matches!(out, Contended::Won("write")));
        assert_eq!(tries.load(Ordering::SeqCst), 4);
        assert_eq!(gateways.load(Ordering::SeqCst), 4, "the gateway each round");
        // Three backoffs of at least half of 5, 10 and 20ms.
        assert!(started.elapsed() >= Duration::from_micros(17_500));
    }

    /// A cancel during the backoff sleep ends the wait at once, as a
    /// cancellation.
    #[tokio::test]
    async fn contended_miss_cancelled_in_backoff() {
        let ct = StdCancellationToken::new();
        let canceller = {
            let ct = ct.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                ct.cancel();
            })
        };
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            contend_for_write(
                || Ok(None::<()>),
                || async { anyhow::Ok(()) },
                || async { anyhow::Ok(None::<()>) },
                &ct,
            ),
        )
        .await
        .expect("a cancel must end the backoff");
        let Err(err) = out else {
            panic!("a cancelled wait must fail");
        };
        assert!(
            err.downcast_ref::<hplugin::error::CancelledError>()
                .is_some(),
            "{err:#}"
        );
        canceller.await.expect("canceller");
    }

    #[derive(Clone, Copy, Debug)]
    enum Arm {
        Gateway,
        Probe,
        Backoff,
    }

    /// Diagnosability (D1): a contended wait that outlasts the notice
    /// threshold is announced — one `ResultLockWaitStart` for the addr, then
    /// one `ResultLockWaitEnd` once it ends — whether it waits on the
    /// gateway, on the read and re-probe, or loops in the backoff. A wait
    /// under the threshold says nothing.
    #[tokio::test]
    async fn contended_wait_is_announced_in_every_arm() {
        let _rt = crate::engine::test_rt_enter();
        let slow = RESULT_LOCK_NOTICE * 4;
        for arm in [Arm::Gateway, Arm::Probe, Arm::Backoff] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (engine, rec) = recording_engine(tmp.path());
            let rs = engine.new_state_with_events(true, None);
            let addr = hmodel::htaddr::parse_addr("//app:dep").expect("addr");
            let ct = StdCancellationToken::new();
            let started = std::time::Instant::now();
            let wait = contend_for_write(
                || {
                    // Backoff: taken until the wait has outlasted the notice.
                    let free = !matches!(arm, Arm::Backoff) || started.elapsed() >= slow;
                    Ok(free.then_some("write"))
                },
                || async move {
                    if matches!(arm, Arm::Gateway) {
                        tokio::time::sleep(slow).await;
                    }
                    anyhow::Ok(())
                },
                || async move {
                    if matches!(arm, Arm::Probe) {
                        tokio::time::sleep(slow).await;
                    }
                    anyhow::Ok(None::<()>)
                },
                &ct,
            );
            let out = engine
                .acquire_with_notice(&rs, &addr, Some("h"), wait)
                .await
                .expect("contend");
            assert!(matches!(out, Contended::Won("write")), "{arm:?}");
            drop(rs);

            let seen = rec.seen.lock().clone();
            let starts = seen
                .iter()
                .filter(|k| {
                    matches!(k, BuildEventKind::ResultLockWaitStart { addr, .. } if addr == "//app:dep")
                })
                .count();
            let ends: Vec<usize> = seen
                .iter()
                .enumerate()
                .filter(|(_, k)| {
                    matches!(k, BuildEventKind::ResultLockWaitEnd { addr } if addr == "//app:dep")
                })
                .map(|(i, _)| i)
                .collect();
            let start_at = seen
                .iter()
                .position(|k| matches!(k, BuildEventKind::ResultLockWaitStart { .. }));
            assert_eq!(starts, 1, "{arm:?}: announced once\n{seen:?}");
            assert_eq!(ends.len(), 1, "{arm:?}: cleared once\n{seen:?}");
            assert!(start_at < ends.first().copied(), "{arm:?}: start, then end");
        }

        // Under the threshold: silent.
        let tmp = tempfile::tempdir().expect("tempdir");
        let (engine, rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let addr = hmodel::htaddr::parse_addr("//app:dep").expect("addr");
        let ct = StdCancellationToken::new();
        let wait = contend_for_write(
            || Ok(Some(())),
            || async { anyhow::Ok(()) },
            || async { anyhow::Ok(None::<()>) },
            &ct,
        );
        engine
            .acquire_with_notice(&rs, &addr, Some("h"), wait)
            .await
            .expect("contend");
        drop(rs);
        assert!(
            !rec.seen
                .lock()
                .iter()
                .any(|k| matches!(k, BuildEventKind::ResultLockWaitStart { .. })),
            "a short wait is not announced"
        );
    }
}
