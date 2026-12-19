use crate::engine::Engine;
use crate::engine::discovery::{
    Discovery, GapScope, Gaps, Stage, is_cancellation, provider_of, walked_package,
};
use crate::engine::error::{CancelledError, CycleError, TargetNotFoundError};
use crate::engine::packages::merge_packages;
use crate::engine::params::{names_no_target, refused_arg};
use crate::engine::provider::ListRequest;
use crate::engine::request_state::RequestState;
use crate::engine::spec::EngineTargetSpec;
use enclose::enclose;
use futures::{FutureExt, Stream, StreamExt, TryStreamExt};
use hcore::hmemoizer::downcast_chain_ref;
use hmodel::htaddr::Addr;
use hmodel::htmatcher;
use hmodel::htmatcher::{ListedFacts, MatchResult};
use hmodel::htpkg::PkgBuf;
use hplugin::provider::TargetMeta;
use rustc_hash::{FxHashMap, FxHashSet};
use std::pin::Pin;
use std::sync::Arc;

/// What one package's discovery task found: its candidates, in provider order,
/// and under [`Discovery::KeepGoing`] whatever it could not resolve.
#[derive(Default)]
pub(super) struct PackageScan {
    pub(super) candidates: Vec<Candidate>,
    skipped: Vec<Skip>,
    /// A provider's `list` of this package failed and was skipped: its
    /// listings are missing, so no merged fact here can be trusted.
    listing_gap: bool,
}

impl PackageScan {
    /// Every provider probed and listed the package: nothing was skipped.
    pub(super) fn complete(&self) -> bool {
        self.skipped.is_empty()
    }

    /// Record what the scan skipped into `gaps`, each at the stage that
    /// failed and under the provider that failed it, and take the skips out
    /// of the scan. True when there was one.
    pub(super) fn record_skips(&mut self, rs: &RequestState, gaps: &Gaps) -> bool {
        let any = !self.skipped.is_empty();
        for skip in self.skipped.drain(..) {
            gaps.record(rs, skip.stage, &skip.provider, skip.scope, skip.error);
        }
        any
    }

    /// The scan's skips as `(provider, error)`, taken out of it: for a
    /// caller that reports them itself rather than into a walk's [`Gaps`].
    pub(super) fn take_skips(&mut self) -> Vec<(String, anyhow::Error)> {
        self.skipped
            .drain(..)
            .map(|s| (s.provider, s.error))
            .collect()
    }
}

/// End a package walk that is failing: flag it as abandoning, which ends the
/// [`Engine::package_scans`] source so nothing further is spawned, then join
/// the scans already running. Called before the error propagates.
///
/// Not optional, and not replaceable by `?`: inside `try_stream!` that yields
/// the error and *returns*, leaving up to K-1 package tasks running with an
/// `Arc<RequestState>` each. They would finish and release it — spawning means
/// they are no longer strandable — but not before `Engine::result` has
/// returned, so the request would deregister late and `drain_bg`, which waits
/// on `bg_pending` rather than on detached tasks, would race it.
async fn abandon<S: Stream>(stop: &std::sync::atomic::AtomicBool, mut per_pkg: Pin<&mut S>) {
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    while per_pkg.next().await.is_some() {}
}

/// One listed target, with what its provider said about it.
pub(crate) struct Candidate {
    pub(crate) addr: Addr,
    pub(crate) facts: ListedFacts,
    /// Which provider listed it: its index in the engine's provider order.
    pub(crate) lister: usize,
}

/// Replace each candidate's facts with what every listing that could describe
/// its addr's target agrees on: per field, the value when every one of them
/// knows it and they agree, unknown otherwise.
///
/// Any provider that lists the addr's name in the package may be the one that
/// resolves it, so each one's description counts: a provider that lists the
/// exact addr describes it with that listing; one that lists the name only
/// with other args describes it with all of those, because its `get` may
/// answer the name whatever the args — the buildfile provider resolves go's
/// `test@<variant>` with the BUILD file's `test` where one is defined. Keyed on
/// the full addr alone, go's facts would decide for the BUILD target. Keyed on
/// the name alone, a provider's own differently-argued targets would blur into
/// one another: go's bare `build` is a `group` and every `build@<variant>` a
/// `bash` link, and every one of them would read as unknown.
///
/// Per addr, so every listing of one addr gets the same facts. Never reorders,
/// drops or dedups a candidate — the query-target walk folds the sequence into
/// a def hash — and the result is independent of provider and listing order.
pub(crate) fn reconcile_by_name(candidates: &mut [Candidate]) {
    let mut by_name: FxHashMap<(&str, &str), Vec<usize>> = FxHashMap::default();
    for (i, c) in candidates.iter().enumerate() {
        by_name
            .entry((c.addr.package.as_str(), c.addr.name.as_str()))
            .or_default()
            .push(i);
    }
    // A name can have hundreds of listings (go lists `build`, `_golist`… once
    // per universe variant), so a group is never scanned pairwise: each
    // lister's listings are folded once, and each addr then costs one lookup
    // per lister — O(group × listers).
    let mut merged: Vec<Option<ListedFacts>> = vec![None; candidates.len()];
    for group in by_name.values() {
        let mut listers: Vec<ListerView<'_>> = Vec::new();
        for c in group.iter().filter_map(|&i| candidates.get(i)) {
            let view = match listers.iter().position(|v| v.lister == c.lister) {
                Some(at) => listers.get_mut(at),
                None => {
                    listers.push(ListerView {
                        lister: c.lister,
                        exact: FxHashMap::default(),
                        whole: c.facts.clone(),
                    });
                    listers.last_mut()
                }
            };
            let Some(view) = view else { continue };
            view.whole.agree(&c.facts);
            view.exact
                .entry(&c.addr)
                .and_modify(|f| f.agree(&c.facts))
                .or_insert_with(|| c.facts.clone());
        }
        let mut by_addr: FxHashMap<&Addr, ListedFacts> = FxHashMap::default();
        for &i in group {
            let Some(c) = candidates.get(i) else { continue };
            let facts = by_addr.entry(&c.addr).or_insert_with(|| {
                // A lister that lists this exact addr describes it by that
                // listing; one that lists the name only otherwise, by all of
                // its listings of the name.
                let mut described = listers
                    .iter()
                    .map(|v| v.exact.get(&c.addr).unwrap_or(&v.whole));
                let mut acc = described.next().cloned().unwrap_or_default();
                for f in described {
                    acc.agree(f);
                }
                acc
            });
            if let Some(slot) = merged.get_mut(i) {
                *slot = Some(facts.clone());
            }
        }
    }
    for (c, facts) in candidates.iter_mut().zip(merged) {
        if let Some(facts) = facts {
            c.facts = facts;
        }
    }
}

/// One lister's listings of one name, for [`reconcile_by_name`]: per exact
/// addr, and all of them, each folded with [`ListedFacts::agree`].
struct ListerView<'a> {
    lister: usize,
    exact: FxHashMap<&'a Addr, ListedFacts>,
    whole: ListedFacts,
}

/// What one package's listings say about families, for a walk that skips
/// them (I2) but reads no other fact: whether [`reconcile_by_name`] is worth
/// its cost there. Allocation-free, one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FamilyListing {
    /// Some listing says `family: true`: reconcile to know which addrs it
    /// covers.
    Reconcile,
    /// Every listing says `family: false`, so every reconciled answer would
    /// too: no candidate here is a family, and nothing needs reconciling.
    NoFamily,
    /// No listing says `true`, but one does not say: reconciling could only
    /// turn some answers into `false`, so each candidate's is unknown and
    /// the walk asks its spec where it must.
    Unknown,
}

impl FamilyListing {
    pub(crate) fn of(candidates: &[Candidate]) -> Self {
        let mut all_false = true;
        for c in candidates {
            match c.facts.family() {
                Some(true) => return Self::Reconcile,
                Some(false) => {}
                None => all_false = false,
            }
        }
        if all_false {
            Self::NoFamily
        } else {
            Self::Unknown
        }
    }

    /// The `family` answer for an unreconciled candidate of this package.
    pub(crate) fn unreconciled(self) -> Option<bool> {
        match self {
            Self::NoFamily => Some(false),
            Self::Reconcile | Self::Unknown => None,
        }
    }
}

/// The selection walk's view of one package's listings: [`reconcile_by_name`],
/// then one candidate per addr, in first-listed order.
pub(crate) fn merge_listings(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    reconcile_by_name(&mut candidates);
    let mut seen: FxHashSet<Addr> = FxHashSet::default();
    candidates.retain(|c| seen.insert(c.addr.clone()));
    candidates
}

/// The advisory half of Invariant 6: a candidate whose listed facts did not
/// decide was resolved anyway, so compare what is known with what it resolved
/// to. Logs, never fails — `heph validate` is where a mismatch is an error.
fn warn_listed_mismatch(
    addr: &Addr,
    facts: &ListedFacts,
    spec: &EngineTargetSpec,
    def: Option<&crate::engine::driver::targetdef::TargetDef>,
) {
    if facts.is_unknown() {
        return;
    }
    for (field, listed, resolved) in
        crate::engine::listed::listed_differences(facts, spec, spec.meta.as_deref(), def)
    {
        tracing::warn!(
            addr = %addr.format(),
            provider = %spec.provider,
            %field,
            %listed,
            %resolved,
            hint = crate::engine::listed::KILL_SWITCH_HINT,
            "listed fact differs from the resolved target; `heph validate` reports it"
        );
    }
}

/// One skipped scope, carried from a package task to the consumer, which owns
/// the sink.
struct Skip {
    stage: Stage,
    provider: String,
    scope: GapScope,
    error: anyhow::Error,
}

impl Engine {
    /// Every target matching `m`, streamed.
    ///
    /// `discovery` decides what a candidate that cannot be resolved costs the
    /// walk — see [`Discovery`]. Under [`Discovery::KeepGoing`] the six places a
    /// walk can fail (a provider's package listing, a package's probe, a
    /// provider's `list`, and a candidate's spec or def where the matcher needs
    /// them, plus `query_spec`'s spec) record into the sink and the walk
    /// carries on. Never skipped, in either mode: cancellation, a panicked
    /// package task, and a candidate that was never there (`TargetNotFound`, a
    /// cycle back to the caller), which is silently dropped as before.
    ///
    /// The nested walk behind query targets
    /// (`EngineProviderExecutor::query`) is a different function and is never
    /// parameterized: its output reaches a def hash, so it is always complete.
    ///
    /// Listed facts decide where they can, under the request's
    /// [`ListedFactsTrust`](crate::engine::listed::ListedFactsTrust): a
    /// candidate whose facts — merged across every listing of its name — rule
    /// it out is dropped without resolving it, and one they rule in is
    /// yielded. Like every addr a selector yields, that match may turn out not
    /// to exist (a listing is a candidate set; see [`skip_unresolvable`]); the
    /// consumers that act on one confirm it. Facts that do not decide leave
    /// the spec, then the def, to decide, as before. Under KeepGoing, a
    /// package whose listings are incomplete decides nothing from facts.
    /// `heph validate` holds every listed fact to its target.
    ///
    /// A family (I2) is yielded like any target: `heph query` lists it. A
    /// match only its def decides is not, since a family has no def, unless
    /// the matcher names it ([`Matcher::names_addr`](htmatcher::Matcher::names_addr)):
    /// then it is yielded, and a build of it refuses it with `FamilyUnbound`.
    pub fn query<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &'a htmatcher::Matcher,
        discovery: Discovery,
    ) -> impl Stream<Item = anyhow::Result<Addr>> + 'a {
        self.query_families(rs, m, discovery, false)
            .map_ok(|(addr, _)| addr)
    }

    /// [`Engine::query`], with whether each match is a family when the walk
    /// knows it: from its resolved meta, or from its listed `family` fact.
    /// `family_facts` reconciles the listings for that fact even when the
    /// matcher reads none, as a selection that skips families wants.
    pub(crate) fn query_families<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &'a htmatcher::Matcher,
        discovery: Discovery,
        family_facts: bool,
    ) -> impl Stream<Item = anyhow::Result<(Addr, Option<bool>)>> + 'a {
        // Merging costs a few map entries and a facts clone (reference-count
        // bumps) per candidate, plus an `Addr` clone per candidate for the
        // selection dedup: only worth it for a walk that will read a fact. A
        // walk that reads only `family` pays it only in a package where some
        // listing says `family: true` ([`FamilyListing`]).
        let trusts = rs.listed_facts_trust().trusts();
        let reads_facts = trusts && m.reads_listed_facts();
        let family_facts = trusts && family_facts;
        // A whole-graph selector (`//...` — a `PackagePrefix` rooted at the empty
        // package) enumerates every target, so its final match count is the total
        // graph size. Recorded for telemetry only when the stream is driven to
        // completion with nothing skipped: an early-dropped, errored or
        // incomplete stream never saw the full graph. Centralized here so every
        // whole-graph caller (query, unscoped validate) is covered without
        // per-command code.
        let whole_graph = m.is_whole_graph();
        async_stream::try_stream! {
            let gaps = discovery.gaps().cloned();
            let keep_going = gaps.is_some();
            let mut skipped_any = false;
            // Multiple providers can surface the same addr (or the same package
            // from `packages()`), so dedup before yielding.
            let mut seen: FxHashSet<Addr> = FxHashSet::default();
            // A provider whose package listing failed covers every package this
            // walk visits (its prefix is the matcher's), so its listings are
            // missing from all of them: a gap must mean "results missing",
            // never a fact decided without a co-lister's say.
            let (pkgs, packages_gap) = self.walk_packages(m, &rs, gaps.as_deref()).await?;
            skipped_any |= packages_gap;

            // Set when the walk is abandoning; see `package_scans`.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

            // Discovery splits in two, and the split is not cosmetic.
            //
            // **Enumeration** — `probe` + `list` per package — is overlapped, `K
            // ≈ 2 * cores` packages in flight. `list` is a whole-package
            // Starlark evaluation for the buildfile provider, the single
            // heaviest synchronous unit in a build, and it was the producer for
            // the entire pipeline running strictly one package at a time.
            //
            // **Matcher evaluation** stays strictly serial, below, and this is
            // load-bearing rather than incidental. The `MatchShrug` arm
            // resolves a candidate's spec/def on a *speculative*
            // `RequestState`, and a speculative chain detects cycles by walking
            // its own breadcrumb list rather than the shared `DepDag`
            // (`RequestState::speculative`). That is only sound while one such
            // chain exists at a time. Run two concurrently and they are
            // mutually invisible, with two consequences, both of which reach a
            // build definition:
            //
            //   1. `mem_spec`/`mem_def` are shared across chains and keyed by
            //      addr alone, and the memoized closure captures whichever
            //      chain created the cell. `get_spec_inner` skips a provider
            //      whose `get` cycles and falls through to the next one, so a
            //      chain-dependent cycle means the *winning* chain decides
            //      which provider resolves the addr — and `hashin` folds
            //      `def.driver`. Whoever wins the race would pick the cache key.
            //   2. Two chains that resolve each other close a cycle neither can
            //      see: the `DepDag` is bypassed, the breadcrumbs are
            //      per-chain, and the memoizer's own cycle detection is off
            //      unless `HEPH_DEBUG_MEMOIZER_CYCLE=1`. That is a hang where
            //      the serial code reported an error.
            //
            // What guarantees one chain at a time is *structural*, not a claim
            // about which matchers reach the arm: the arm lives in the consumer
            // of the fan-out, inside this one linear generator body, so while it
            // awaits `get_spec`/`get_def` the stream below is not polled at all.
            // (Do not weaken this to "the shrug arm is rare". It is not —
            // `Matcher::Label` shrugs for every candidate whose provider did
            // not list its labels, or whose providers listed it differently; and
            // `Matcher::TreeOutputTo` shrugs at both the addr and the spec
            // level, so `heph validate`, `heph tool gen-gitignore` and
            // `heph query 'tree_output()'` drive `get_spec` *and* `get_def` for
            // every target in the workspace through it.)
            //
            // The guarantee is per **walk**, not per engine: `heph validate`
            // runs three `Engine::query` walks concurrently on one
            // `RequestState` (`src/commands/validate.rs`), two of them with
            // `TreeOutputTo`, so speculative chains from different walks can
            // still overlap. That exposure predates this change — the loops here
            // neither create nor close it — but it is the reason widening the
            // arm needs the speculative cycle check to become shared state
            // first, which is a separate change.
            //
            // `buffered`, never `buffer_unordered`: the emission order is what
            // `heph query` prints and the order `Engine::result` admits targets
            // in, and it must not depend on which BUILD file the OS scheduler
            // finished first. `buffered` yields in submission order, so the
            // sequence — and every candidate's position in it — is exactly the
            // one the serial loop produced. (The nested walk in
            // `EngineProviderExecutor::query` makes the same choice for a
            // stronger reason: its order carries through `pluginquery`'s `deps`
            // into `plugingroup`, which folds them in order into a def hash.)
            //
            // Each package is its own spawned task (`package_scans` says why),
            // and `buffered` over those `JoinHandle`s still yields in
            // submission order, so the emitted sequence is unchanged.
            let per_pkg = Arc::clone(&self)
                .package_scans(rs.clone(), pkgs, keep_going, Arc::clone(&stop))
                .buffered(crate::engine::fanout::discovery_concurrency());
            futures::pin_mut!(per_pkg);

            // Every way out of the walk on an error goes through this one value,
            // never through `?` straight out, so it can be `abandon`ed first.
            let fatal: Option<anyhow::Error> = 'walk: loop {
                let mut scan = match per_pkg.next().await {
                    None => break 'walk None,
                    Some(Ok(scan)) => scan,
                    Some(Err(e)) => break 'walk Some(e),
                };
                if let Some(gaps) = &gaps {
                    skipped_any |= scan.record_skips(&rs, gaps);
                }
                // Every provider's listing of a package is in this one scan, so
                // this is where they are reconciled. Not worth an `Addr` clone
                // per candidate when the matcher never reads a fact.
                let complete = !packages_gap && !scan.listing_gap;
                let family_listing = if complete && family_facts && !reads_facts {
                    FamilyListing::of(&scan.candidates)
                } else {
                    FamilyListing::Unknown
                };
                let facts_usable = complete
                    && (reads_facts || family_listing == FamilyListing::Reconcile);
                let candidates = if facts_usable {
                    self.count_listing_merge();
                    merge_listings(scan.candidates)
                } else {
                    scan.candidates
                };
                for Candidate { addr, facts, .. } in candidates {
                    let facts = if facts_usable { &facts } else { &ListedFacts::UNKNOWN };
                    let verdict = m.matches_listed(&addr, facts);
                    match verdict {
                        MatchResult::MatchYes => {
                            let family = if facts_usable {
                                facts.family()
                            } else {
                                family_listing.unreconciled()
                            };
                            if seen.insert(addr.clone()) { yield (addr, family); }
                        }
                        MatchResult::MatchNo => {}
                        MatchResult::MatchShrug => {
                            // Speculative inspection: resolve the candidate's spec/def only
                            // to evaluate the matcher, on a speculative rs so a rejected
                            // candidate records no edge in the shared dep DAG (which would
                            // otherwise close a false cycle later). One chain at a time
                            // *within this walk* — see the note above the fan-out, which
                            // also records the engine-level exposure across walks.
                            let spec_rs = rs.speculative();
                            let spec = match Arc::clone(&self).get_spec(spec_rs.clone(), &addr).await {
                                Ok(spec) => spec,
                                // A candidate that was never there, or whose target
                                // refuses its args (see `skip_unresolvable`). (Any
                                // not-found in the chain reads as this one:
                                // `get_spec_no_track` rewrites it to the candidate's
                                // own addr.)
                                Err(e) if names_no_target(&addr, &e) => continue,
                                Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => continue,
                                Err(e) => match &gaps {
                                    Some(gaps) if !is_cancellation(&rs, &e) => {
                                        skipped_any = true;
                                        let provider = provider_of(&e).to_owned();
                                        gaps.record(&rs, Stage::Spec, &provider, GapScope::Target(addr.clone()), e);
                                        continue;
                                    }
                                    _ => break 'walk Some(e),
                                },
                            };

                            let by_spec = crate::engine::matcher_spec::match_spec(m, &spec);
                            if by_spec != MatchResult::MatchShrug {
                                warn_listed_mismatch(&addr, facts, &spec, None);
                            }
                            let family = spec.meta.as_deref().is_some_and(TargetMeta::is_family);
                            match by_spec {
                                MatchResult::MatchYes => {
                                    if seen.insert(addr.clone()) { yield (addr, Some(family)); }
                                }
                                MatchResult::MatchNo => {}
                                // A family has no def to decide on (I2). One
                                // the matcher names is yielded all the same,
                                // so its build refuses it with `FamilyUnbound`
                                // rather than the selection running nothing,
                                // as on every other matcher shape.
                                MatchResult::MatchShrug if family => {
                                    if m.names_addr(&addr) && seen.insert(addr.clone()) {
                                        yield (addr, Some(true));
                                    }
                                }
                                MatchResult::MatchShrug => {
                                    let def = match Arc::clone(&self).get_def(spec_rs.clone(), &addr).await {
                                        Ok(def) => def,
                                        // Cycle means this candidate transitively depends on the
                                        // query caller — it cannot be a result. Skip it.
                                        Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => continue,
                                        Err(e) => match &gaps {
                                            Some(gaps) if !is_cancellation(&rs, &e) => {
                                                skipped_any = true;
                                                gaps.record(&rs, Stage::Def, &spec.provider, GapScope::Target(addr.clone()), e);
                                                continue;
                                            }
                                            _ => break 'walk Some(e),
                                        },
                                    };

                                    warn_listed_mismatch(&addr, facts, &spec, Some(&def.target_def));
                                    if crate::engine::matcher_target::match_target(
                                        m,
                                        &spec,
                                        &def.target_def,
                                    ) == MatchResult::MatchYes
                                        && seen.insert(addr.clone())
                                    {
                                        yield (addr, Some(false));
                                    }
                                }
                            }
                        }
                    }
                }
            };

            if let Some(e) = fatal {
                abandon(&stop, per_pkg).await;
                Err(e)?;
            }

            if whole_graph && !skipped_any {
                htelemetry::telemetry::record_graph_size(seen.len() as u64);
            }
        }
    }

    /// The packages a walk over `m` scans: [`Engine::packages`], or under
    /// keep-going (`gaps`) [`Engine::packages_keep_going`]. The `bool` is
    /// whether a provider's package listing was skipped — then its listings
    /// are missing from every package the walk visits.
    async fn walk_packages(
        &self,
        m: &htmatcher::Matcher,
        rs: &Arc<RequestState>,
        gaps: Option<&Gaps>,
    ) -> anyhow::Result<(Vec<String>, bool)> {
        match gaps {
            None => Ok((self.packages(m, rs).await?, false)),
            Some(gaps) => self.packages_keep_going(m, rs, gaps).await,
        }
    }

    /// The producer half of a package walk ([`Engine::query`],
    /// [`Engine::listed_candidates`]): one future per package of `pkgs`, in
    /// order, each a spawned [`Engine::scan_package`] task. The caller picks
    /// `buffered` (order matters) or `buffer_unordered` and consumes the scans.
    ///
    /// `stop` is set by the caller when the walk is abandoning. `Buffered`
    /// refills its queue from the underlying iterator on every poll, so a
    /// drain would still *visit* all N packages — what the flag removes is the
    /// cost of each: it ends the source, and a package that has not started
    /// falls straight through instead of paying a whole-package Starlark
    /// evaluation for a walk whose answer nobody wants.
    ///
    /// No package-scope prune here: `pkgs` (from [`Engine::walk_packages`])
    /// holds only packages `m` can match, whatever the provider did with
    /// `ListPackagesRequest::prefix`. That matters because `list` is a
    /// whole-package Starlark evaluation for the buildfile provider — a scoped
    /// selector (`//foo/...`, `label(l) && //foo/...`, a bare `//foo:bar`) must
    /// not pay to evaluate every BUILD file in the repo only to throw the
    /// results away at the addr check.
    ///
    /// Each package runs as its own task, not merely as a future inside the
    /// buffer. That is what makes `query`'s serial consumer safe.
    ///
    /// Both walks must be polled inside a tokio runtime because of it. Every
    /// caller today is (the commands, `Engine::result`'s walk task,
    /// `pluginquery::get`, and the stabby host's `DynFuture`, which host
    /// workers poll) — but the surrounding code is otherwise runtime-agnostic,
    /// and `HostExecutor::note_dep` already drives an engine future with
    /// `block_on` across the synchronous seam, so state the precondition rather
    /// than leave it to be rediscovered.
    ///
    /// `pluginbuildfile::probe`/`list` reach `run_pkg`, which takes a
    /// `PKG_EVAL_SLOTS` permit (a global semaphore sized `cores`). When `query`
    /// was written the permit was held across `run_pkg`'s
    /// `blocking::run(..).await`, and as plain futures the holders advanced
    /// only when the consumer polled the stream — while `query`'s consumer
    /// stops polling it the moment it awaits `get_spec`/`get_def` in the
    /// `MatchShrug` arm, which itself can need a permit for another package.
    /// `Semaphore` is FIFO: the consumer queued behind `cores` futures that
    /// could not advance. Deadlock. `run_pkg` has since moved the permit
    /// *into* the blocking job (released on the pool thread, no poll required —
    /// see its comment), which makes that specific wedge impossible on its
    /// own. Spawning stays as the structural half of the fix: `run_pkg` is
    /// reachable from arbitrary provider code, and the walk cannot know what
    /// those bodies acquire and hold across an await — spawned, they are
    /// polled by the runtime regardless of what the consumer is doing, so no
    /// such resource can wedge the walk again. It also keeps packages
    /// progressing while the consumer parks in the `MatchShrug` arm.
    /// `discovery_fanout_does_not_starve_the_matcher_consumer` models the
    /// original shape.
    ///
    /// `spawn_with_cycle_ctx`, not bare `tokio::spawn`, for the reason
    /// `Engine::result` uses it one level up: the body calls
    /// `Memoizer::once`, and without the inherited frame those calls get no
    /// wait-for edge, so a cycle through them hangs instead of reporting
    /// `MemoizerCycleError`.
    fn package_scans(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        pkgs: Vec<String>,
        keep_going: bool,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> impl Stream<Item = impl Future<Output = anyhow::Result<PackageScan>> + Send> + Send + use<>
    {
        // Callback surface handed to each `list` so a provider can gather
        // config beyond the package ancestry (e.g. the go module variant
        // universe via `states_under`). `for_list`, so a reentrant
        // `executor.query()` called from inside a `list()` is caught rather
        // than silently nested — see its doc comment in `result.rs`.
        let executor: Arc<dyn hplugin::provider::ProviderExecutor> =
            Arc::new(crate::engine::result::EngineProviderExecutor::for_list(
                Arc::downgrade(&self),
                rs.clone(),
            ));
        futures::stream::iter(
            pkgs.into_iter()
                // Ends the source once the walk is abandoning, rather than
                // letting the buffer keep refilling from it. It pulls a
                // replacement on every poll, and each pull *spawns*, so a plain
                // drain over a 20k-package workspace would spawn 20k tasks just
                // to have each one bail. Ending the iterator makes the drain
                // await only the <=K handles already spawned.
                .take_while(
                    enclose!((stop) move |_| !stop.load(std::sync::atomic::Ordering::Relaxed)),
                )
                .map(move |pkg_str| {
                    let pkg = PkgBuf::from(pkg_str);
                    // Spawned here rather than through a later `.map()`:
                    // handing the async block to a generic fn through a
                    // combinator makes its captured lifetimes late-bound and
                    // trips "implementation of `FnOnce` is not general enough".
                    hcore::hmemoizer::spawn_with_cycle_ctx(
                        enclose!((self => engine, rs, executor, stop) async move {
                            // An abandoned walk must not start evaluating packages
                            // it has not reached yet — that is what keeps the
                            // callers' drains (and `Engine::result`'s) to a cheap
                            // poll per remaining package instead of a package
                            // evaluation per remaining package.
                            //
                            // `Err`, never `Ok` with nothing in it: an empty
                            // package and a package the walk never looked at must
                            // not read the same. Under `KeepGoing` a package that
                            // could not be scanned is a recorded skip the command
                            // reports; a cancelled one is neither, it ends the walk.
                            if rs.ctoken().is_cancelled()
                                || stop.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                return Err(anyhow::Error::new(CancelledError));
                            }
                            engine.scan_package(&rs, &executor, pkg, keep_going).await
                        }),
                    )
                    .map(|joined| match joined {
                        Ok(res) => res,
                        Err(e) => {
                            Err(anyhow::Error::new(e).context("package discovery task panicked"))
                        }
                    })
                }),
        )
    }

    /// Probe `pkg` and collect every provider's listing of it, in provider
    /// order. Under keep-going (`keep_going`) a failed probe or `list` is a
    /// recorded skip in the scan rather than an error.
    pub(super) async fn scan_package(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        executor: &Arc<dyn hplugin::provider::ProviderExecutor>,
        pkg: PkgBuf,
        keep_going: bool,
    ) -> anyhow::Result<PackageScan> {
        let mut scan = PackageScan::default();
        let states = match Arc::clone(&self).probe_segments(rs, &pkg).await {
            Ok(states) => states,
            Err(e) if keep_going && !is_cancellation(rs, &e) => {
                scan.skipped.push(Skip {
                    stage: Stage::Probe,
                    provider: provider_of(&e).to_string(),
                    scope: GapScope::Package(pkg.clone()),
                    error: e,
                });
                return Ok(scan);
            }
            Err(e) => return Err(walked_package(e, &pkg)),
        };

        for (lister, provider) in self.providers.iter().enumerate() {
            let listed = provider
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
                        executor: Arc::clone(executor),
                    },
                    rs.ctoken(),
                )
                .await
                // Drained before the next await.
                .and_then(|it| it.collect::<anyhow::Result<Vec<_>>>());
            let raw = match listed {
                Ok(raw) => raw,
                // The other providers' candidates in this package are still
                // good.
                Err(e) if keep_going && !is_cancellation(rs, &e) => {
                    scan.skipped.push(Skip {
                        stage: Stage::List,
                        provider: provider.name.clone(),
                        scope: GapScope::Package(pkg.clone()),
                        error: e,
                    });
                    scan.listing_gap = true;
                    continue;
                }
                Err(e) => return Err(walked_package(e, &pkg)),
            };

            for item in raw {
                if item.addr.package == pkg {
                    scan.candidates.push(Candidate {
                        addr: item.addr,
                        facts: item.facts,
                        lister,
                    });
                }
            }
        }

        Ok(scan)
    }

    /// Every candidate a provider lists for an address-decidable `m`, one per
    /// addr, with its merged listed facts, and **without resolving any of
    /// them**: a listed candidate may not exist. This is the walk behind the
    /// fast `heph inspect labels`, which reads each candidate's listed labels
    /// instead of its spec.
    ///
    /// A candidate's facts are [`ListedFacts::UNKNOWN`] when they cannot be
    /// trusted: the request ignores listed facts (`HEPH_NO_LISTED_FACTS=1`), or
    /// a provider's package listing or its `list` of this package was skipped
    /// under keep-going, so a co-lister that could disagree is missing.
    ///
    /// `m` must be decidable from an addr ([`htmatcher::Matcher::is_addr_only`]),
    /// or the stream is a single error before anything is listed; a candidate
    /// the addr does not select is dropped. Packages are yielded in completion
    /// order.
    ///
    /// A whole-graph `m` driven to completion with nothing skipped records the
    /// graph size, as [`Engine::query`] does: the count of candidates yielded.
    pub(crate) fn listed_candidates<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &'a htmatcher::Matcher,
        discovery: Discovery,
    ) -> impl Stream<Item = anyhow::Result<Candidate>> + 'a {
        let trusted = rs.listed_facts_trust().trusts();
        let whole_graph = m.is_whole_graph();
        async_stream::try_stream! {
            if !m.is_addr_only() {
                Err(anyhow::anyhow!(
                    "listed_candidates: {m:?} cannot be decided from an addr"
                ))?;
            }
            let gaps = discovery.gaps().cloned();
            let keep_going = gaps.is_some();
            let (pkgs, packages_gap) = self.walk_packages(m, &rs, gaps.as_deref()).await?;
            let mut skipped_any = packages_gap;
            let mut yielded: u64 = 0;

            // Spawned like `query`'s packages, and on an error raised inside
            // this walk, joined before it propagates: a package task must not
            // outlive the walk holding the request state. (A consumer that
            // drops the stream early detaches the tasks in flight, as it does
            // for `query`'s.)
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let per_pkg = Arc::clone(&self)
                .package_scans(rs.clone(), pkgs, keep_going, Arc::clone(&stop))
                .buffer_unordered(crate::engine::fanout::discovery_concurrency());
            futures::pin_mut!(per_pkg);

            let fatal: Option<anyhow::Error> = loop {
                let mut scan = match per_pkg.next().await {
                    None => break None,
                    Some(Ok(scan)) => scan,
                    Some(Err(e)) => break Some(e),
                };
                if let Some(gaps) = &gaps {
                    skipped_any |= scan.record_skips(&rs, gaps);
                }
                let facts_usable = trusted && !packages_gap && !scan.listing_gap;
                for mut c in merge_listings(scan.candidates) {
                    // Addr-only (checked above), so never a shrug.
                    if m.matches_addr(&c.addr) != MatchResult::MatchYes {
                        continue;
                    }
                    if !facts_usable {
                        c.facts = ListedFacts::UNKNOWN;
                    }
                    yielded += 1;
                    yield c;
                }
            };

            if let Some(e) = fatal {
                abandon(&stop, per_pkg).await;
                Err(e)?;
            }

            if whole_graph && !skipped_any {
                htelemetry::telemetry::record_graph_size(yielded);
            }
        }
    }

    /// The spec of a candidate [`Engine::query`] or
    /// [`Engine::listed_candidates`] yielded, or `None` when it does not exist
    /// (see [`skip_unresolvable`]) or, under keep-going, cannot be resolved —
    /// then the failure is recorded in `gaps`.
    pub(crate) async fn resolve_candidate_spec(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        gaps: Option<Arc<Gaps>>,
        addr: Addr,
    ) -> anyhow::Result<Option<Arc<EngineTargetSpec>>> {
        match skip_unresolvable(&addr, self.get_spec(rs.clone(), &addr).await) {
            Err(e) => match &gaps {
                Some(gaps) if !is_cancellation(&rs, &e) => {
                    let provider = provider_of(&e).to_owned();
                    gaps.record(
                        &rs,
                        Stage::Spec,
                        &provider,
                        GapScope::Target(addr.clone()),
                        e,
                    );
                    Ok(None)
                }
                _ => Err(e),
            },
            res => res,
        }
    }

    /// [`Engine::packages`] for a keep-going walk: every provider whose listing
    /// succeeded, merged the same way, with each failed listing recorded in
    /// `gaps`. The `bool` is whether anything was recorded.
    ///
    /// Reads the same memoized per-provider cells and never writes a short list
    /// into them, so `states_under` — which reaches a def hash — still sees the
    /// failure as an `Err`.
    async fn packages_keep_going(
        &self,
        m: &htmatcher::Matcher,
        rs: &Arc<RequestState>,
        gaps: &Gaps,
    ) -> anyhow::Result<(Vec<String>, bool)> {
        let mut listed = Vec::with_capacity(self.providers.len());
        let mut skipped = false;
        let lists = self.provider_packages(m, rs).await;
        for (provider, res) in self.providers.iter().zip(lists) {
            match res {
                Ok(pkgs) => listed.push(pkgs),
                Err(e) if is_cancellation(rs, &e) => return Err(e),
                Err(e) => {
                    skipped = true;
                    gaps.record(rs, Stage::Packages, &provider.name, GapScope::Listing, e);
                }
            }
        }
        Ok((merge_packages(m, &listed), skipped))
    }

    /// [`Engine::query`] one tier up: the **spec** of every target matching `m`,
    /// with the candidates that don't resolve already dropped (see
    /// [`skip_unresolvable`]).
    ///
    /// This is what a walk that reads specs should use. Resolving `query`'s
    /// addrs by hand is the same four lines of `TargetNotFoundError` downcast at
    /// every call site, and getting them wrong turns one unresolvable candidate
    /// into a failed walk.
    ///
    /// Specs are resolved off the addr stream with a bounded in-flight set and
    /// yielded in completion order, so nothing is materialized in bulk: a
    /// whole-graph selector can be many thousands of addrs.
    ///
    /// Under [`Discovery::KeepGoing`] a matched candidate whose spec fails is
    /// recorded and dropped like any other skip, rather than ending the stream.
    pub fn query_spec<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &'a htmatcher::Matcher,
        discovery: Discovery,
    ) -> impl Stream<Item = anyhow::Result<Arc<EngineTargetSpec>>> + 'a {
        // Cap in-flight spec resolutions; the engine's own semaphores gate the
        // real work, this just bounds the orchestration set held off the stream.
        let concurrency = crate::engine::fanout::discovery_concurrency();
        let gaps = discovery.gaps().cloned();

        Arc::clone(&self)
            .query(rs.clone(), m, discovery)
            .map_ok(move |addr| {
                Arc::clone(&self).resolve_candidate_spec(rs.clone(), gaps.clone(), addr)
            })
            .try_buffer_unordered(concurrency)
            .try_filter_map(|spec| std::future::ready(Ok(spec)))
    }

    /// [`Engine::query`], keeping only the targets that exist: every match is
    /// resolved, whether a listed fact, the spec or the addr alone selected
    /// it, and a candidate that does not resolve is dropped as
    /// [`Engine::confirm_match`] drops one. A candidate the walk rules out is
    /// never resolved here, so a listed No still costs no `get`.
    ///
    /// Yields in the walk's order (`try_buffered`), resolving as many matches
    /// at once as `heph r` confirms.
    pub fn query_existing<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &'a htmatcher::Matcher,
        discovery: Discovery,
    ) -> impl Stream<Item = anyhow::Result<Addr>> + 'a {
        let gaps = discovery.gaps().cloned();
        let limit = Self::top_level_spawn_limit(self.fan_out);
        Arc::clone(&self)
            .query(rs.clone(), m, discovery)
            .map_ok(move |addr| Arc::clone(&self).confirm_exists(rs.clone(), gaps.clone(), addr))
            .try_buffered(limit)
            .try_filter_map(futures::future::ok)
    }
}

impl Engine {
    /// Whether an addr `query` yielded for `m` exists, for a caller that must
    /// not act on one that does not: `Some(addr)` if it does, `None` to drop it.
    ///
    /// Every match is resolved but one the selection names outright
    /// ([`Matcher::names_addr`](htmatcher::Matcher::names_addr)). A provider
    /// may list a candidate `get` declines (go lists `test` in every package,
    /// and `build` for every variant of a library, and only `go list` knows
    /// which of them exist), and neither a label selection nor a package
    /// selection (`//pkg/...`) may fail on it. A named addr (`//a:x`) passes
    /// through untouched, so a missing target asked for by name still errors
    /// where it always did.
    ///
    /// Resolving a package selection's matches here costs nothing extra:
    /// each survivor is built by this request, and its spec is memoized.
    ///
    /// Only a not-found naming *this* addr drops it (see
    /// [`skip_unresolvable`]): one naming a dependency is a real missing
    /// dependency and fails. A match the addr decides is selected whatever
    /// else its spec does, so any other failure is left to its build. A match
    /// selected on what its spec says drops what the walk's serial arm drops
    /// for the same candidate — a cycle back through it, and under
    /// [`Discovery::KeepGoing`] a spec failure, recorded as a skip.
    ///
    /// A family (I2) the matcher does not name is skipped, before anything
    /// asks whether it is an entrypoint: on its listed `family` fact
    /// (`listed_family`, from [`Engine::query_families`]) when known, else
    /// on its spec's meta. A family the matcher names (`//p:t`, one of
    /// `//a //b`, or `//p:t` under an `and` with a label filter or a
    /// predicate only a def decides) is kept,
    /// and its build refuses it with `FamilyUnbound` and the bind hint
    /// rather than the selection running nothing. A spec that does not
    /// resolve while only the family question asked for it is kept too: its
    /// build reports the failure, as before.
    pub(crate) async fn confirm_match(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        gaps: Option<Arc<Gaps>>,
        m: &htmatcher::Matcher,
        addr: Addr,
        listed_family: Option<bool>,
    ) -> anyhow::Result<Confirmed> {
        // Named, so never dropped nor skipped as a family: its build refuses
        // an unbound family.
        if m.names_addr(&addr) {
            return Ok(Confirmed::Selected(addr));
        }
        if listed_family == Some(true) {
            return Ok(Confirmed::Family(addr));
        }
        let family_of =
            |spec: &EngineTargetSpec| spec.meta.as_deref().is_some_and(TargetMeta::is_family);
        if m.matches_addr(&addr) != MatchResult::MatchYes {
            return Ok(match self.resolve_existing(rs, gaps, &addr).await? {
                Some(spec) if family_of(&spec) => Confirmed::Family(addr),
                Some(_) => Confirmed::Selected(addr),
                None => Confirmed::Dropped,
            });
        }
        // Selected by its addr, so selected whatever its spec says: the only
        // question is whether it exists. Any other failure is the target's own
        // and its build reports it (per target, under `--no-fail-fast`), as it
        // did before this check; the spec is memoized, so it is not resolved
        // twice.
        Ok(
            match skip_unresolvable(&addr, self.get_spec(rs, &addr).await) {
                Ok(None) => {
                    dropped_unresolved(&addr);
                    Confirmed::Dropped
                }
                Ok(Some(spec)) if family_of(&spec) => Confirmed::Family(addr),
                Ok(Some(_)) | Err(_) => Confirmed::Selected(addr),
            },
        )
    }

    /// [`Engine::confirm_match`] without the addr shortcut: every addr is
    /// resolved, so `Some` means it exists, whatever decided the match.
    async fn confirm_exists(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        gaps: Option<Arc<Gaps>>,
        addr: Addr,
    ) -> anyhow::Result<Option<Addr>> {
        Ok(self.resolve_existing(rs, gaps, &addr).await?.map(|_| addr))
    }

    /// A def walk's `get_def`: `None` for a candidate that does not resolve
    /// standalone ([`skip_unresolvable`]) and for a family (I2), which has no
    /// def to walk — `get_def` would refuse it with `FamilyUnbound`, and a
    /// walk over a selection is no request to bind one. `heph validate`'s
    /// link check and the codegen walks resolve defs through this.
    ///
    /// A spec that fails to resolve is left to `get_def`, so the error a
    /// walk reports is the one it reported before families existed.
    pub async fn walk_def(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Option<Arc<crate::engine::result::ExtendedTargetDef>>> {
        if let Ok(spec) = Arc::clone(&self).get_spec(Arc::clone(&rs), addr).await
            && spec.meta.as_deref().is_some_and(TargetMeta::is_family)
        {
            tracing::debug!(addr = %addr.format(), "family skipped by a def walk");
            return Ok(None);
        }
        skip_unresolvable(addr, self.get_def(rs, addr).await)
    }

    /// [`Engine::confirm_exists`], with the spec it resolved.
    async fn resolve_existing(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        gaps: Option<Arc<Gaps>>,
        addr: &Addr,
    ) -> anyhow::Result<Option<Arc<EngineTargetSpec>>> {
        let addr = addr.clone();
        match skip_unresolvable(&addr, self.get_spec(rs.clone(), &addr).await) {
            Ok(Some(spec)) => Ok(Some(spec)),
            Ok(None) => {
                dropped_unresolved(&addr);
                Ok(None)
            }
            Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => Ok(None),
            Err(e) => match &gaps {
                Some(gaps) if !is_cancellation(&rs, &e) => {
                    let provider = provider_of(&e).to_owned();
                    gaps.record(
                        &rs,
                        Stage::Spec,
                        &provider,
                        GapScope::Target(addr.clone()),
                        e,
                    );
                    Ok(None)
                }
                _ => Err(e),
            },
        }
    }
}

impl Engine {
    /// Record one package's listings reconciled by a walk: the witness a
    /// test reads through [`Engine::listing_merges`]. Nothing outside the
    /// test build.
    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(clippy::unused_self, reason = "counts only in the test build")
    )]
    pub(crate) fn count_listing_merge(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.listing_merges
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Test-only: how many package listings this engine's walks have
    /// reconciled ([`reconcile_by_name`]).
    #[cfg(any(test, feature = "test-support"))]
    pub fn listing_merges(&self) -> u64 {
        self.listing_merges
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Silent to the user by design; here for "why wasn't X selected?".
fn dropped_unresolved(addr: &Addr) {
    tracing::debug!(
        addr = %addr.format(),
        "selected candidate did not resolve; dropped from the selection"
    );
}

/// What [`Engine::confirm_match`] made of a match.
#[derive(Debug)]
pub(crate) enum Confirmed {
    /// Built by the selection.
    Selected(Addr),
    /// Never there: dropped silently.
    Dropped,
    /// A family the selection skips (I2), counted in its summary.
    Family(Addr),
}

/// Drop a [`Engine::query`] candidate that cannot be resolved standalone.
///
/// A provider's `list` is a **candidate** set, not a target list: it may
/// advertise an addr `get` declines — go's per-package target set, for one, is
/// only known once `go list` has run, so `list` emits the superset and `get`
/// narrows it. A walk over query results must expect that and skip such a
/// candidate rather than fail: it is not a broken target, it is a target that
/// was never there.
///
/// Only a `TargetNotFound` naming **this same addr** counts. One naming a
/// *different* addr came from resolving a dependency of this target — a real
/// missing dependency, which still propagates.
///
/// So does a refusal of **this same addr's** args
/// ([`ParamError::UndeclaredArg`](crate::engine::params::ParamError::UndeclaredArg)):
/// the target that answers the name takes no such arg, so the address is
/// not a target either. That is a provider listing a name under args (go's
/// `build@v=…`) that another provider's target answers first. Named outright
/// it is never dropped here ([`Engine::confirm_match`]), and its build
/// reports the refusal; `heph validate` reports the listing
/// ([`ListedFactMismatch::ArgsRefused`](crate::engine::listed::ListedFactMismatch::ArgsRefused)).
///
/// [`Engine::query_spec`] applies this already; call it directly only where the
/// resolution isn't stream-shaped (a `join_all_failable` fan-out that must
/// report every failure, or a def-tier walk):
///
/// ```ignore
/// let Some(def) = skip_unresolvable(&addr, engine.get_def(rs, &addr).await)? else {
///     return Ok(Vec::new());
/// };
/// ```
pub fn skip_unresolvable<T>(addr: &Addr, res: anyhow::Result<T>) -> anyhow::Result<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e)
            if downcast_chain_ref::<TargetNotFoundError>(&e).is_some_and(|nf| nf.addr == *addr)
                || refused_arg(addr, &e).is_some() =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use futures::TryStreamExt;
    use hbuiltins::pluginstatictarget;
    use hmodel::htmatcher::Matcher;
    use std::collections::HashMap;
    use tempfile::tempdir;

    mod merge {
        use super::*;

        fn cand(lister: usize, addr: &str, facts: ListedFacts) -> Candidate {
            Candidate {
                addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
                facts,
                lister,
            }
        }

        fn shown(cs: &[Candidate]) -> Vec<(String, ListedFacts)> {
            cs.iter()
                .map(|c| (c.addr.format(), c.facts.clone()))
                .collect()
        }

        /// Every permutation of `items`.
        fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
            if items.len() <= 1 {
                return vec![items.to_vec()];
            }
            let mut out = Vec::new();
            for i in 0..items.len() {
                let mut rest = items.to_vec();
                let head = rest.remove(i);
                for mut tail in permutations(&rest) {
                    tail.insert(0, head.clone());
                    out.push(tail);
                }
            }
            out
        }

        /// C19–C21: whatever order the providers and their listings come in,
        /// each addr merges to the same facts — known only where every listing
        /// that could describe it knows the field and they agree — and
        /// `reconcile_by_name` neither reorders nor drops a candidate.
        ///
        /// Provider 0 is go-like (`test@v=…`, a bare `build` group and a
        /// `build@v=1` link); provider 1 is BUILD-like (a bare `test` that its
        /// `get` would answer for any args).
        #[test]
        fn merge_is_order_independent() {
            let fact = |labels: &[&str], driver: &str| {
                ListedFacts::default()
                    .with_labels(labels.iter().copied())
                    .with_driver(driver)
            };
            let unknown = ListedFacts::default();
            let listings = [
                cand(0, "//p:test@v=1", fact(&["test"], "exec")),
                cand(1, "//p:test", fact(&["test"], "bash")),
                cand(0, "//p:test@v=2", fact(&["test"], "exec")),
                cand(0, "//p:lib", fact(&[], "go_compile")),
                cand(0, "//p:fmt", unknown.clone()),
                cand(1, "//p:fmt", fact(&[], "exec")),
                cand(0, "//p:build", fact(&[], "group")),
                cand(0, "//p:build@v=1", fact(&[], "bash")),
            ];
            let want = |addr: &str| match addr {
                // Every lister of `test` agrees on the labels; the BUILD
                // target's driver differs from go's.
                "//p:test@v=1" | "//p:test@v=2" | "//p:test" => {
                    ListedFacts::default().with_labels(["test"])
                }
                "//p:lib" => fact(&[], "go_compile"),
                // One provider's own targets do not blur into one another.
                "//p:build" => fact(&[], "group"),
                "//p:build@v=1" => fact(&[], "bash"),
                _ => unknown.clone(),
            };
            let indices: Vec<usize> = (0..listings.len()).collect();
            for order in permutations(&indices) {
                let mut cs: Vec<Candidate> = order
                    .iter()
                    .filter_map(|&i| listings.get(i))
                    .map(|c| Candidate {
                        addr: c.addr.clone(),
                        facts: c.facts.clone(),
                        lister: c.lister,
                    })
                    .collect();
                let before: Vec<String> = cs.iter().map(|c| c.addr.format()).collect();
                reconcile_by_name(&mut cs);
                let after: Vec<String> = cs.iter().map(|c| c.addr.format()).collect();
                assert_eq!(before, after, "the sequence is untouched");
                for c in &cs {
                    assert_eq!(c.facts, want(&c.addr.format()), "{order:?}");
                }
            }
        }

        /// C31: one provider listing one addr twice, differently, is unknown;
        /// twice the same way is that value. The selection view keeps one
        /// candidate per addr.
        #[test]
        fn duplicate_listing_with_different_facts_is_unknown() {
            let a = ListedFacts::default().with_labels(["test"]);
            let b = ListedFacts::default().with_labels(["other"]);
            let merged = merge_listings(vec![
                cand(0, "//p:t", a.clone()),
                cand(0, "//p:t", b),
                cand(0, "//p:same", a.clone()),
                cand(0, "//p:same", a.clone()),
            ]);
            assert_eq!(
                shown(&merged),
                vec![
                    ("//p:t".to_string(), ListedFacts::default()),
                    ("//p:same".to_string(), a),
                ]
            );
        }

        /// The rule `reconcile_by_name` implements, stated pairwise: a
        /// candidate agrees with every listing of its name that is either of
        /// its own addr, or by a lister that does not list its addr exactly.
        fn reconcile_pairwise(cs: &[Candidate]) -> Vec<ListedFacts> {
            let exact: FxHashSet<(usize, &Addr)> = cs.iter().map(|c| (c.lister, &c.addr)).collect();
            cs.iter()
                .map(|c| {
                    let mut facts = c.facts.clone();
                    for o in cs
                        .iter()
                        .filter(|o| o.addr.package == c.addr.package && o.addr.name == c.addr.name)
                    {
                        if o.addr == c.addr || !exact.contains(&(o.lister, &c.addr)) {
                            facts.agree(&o.facts);
                        }
                    }
                    facts
                })
                .collect()
        }

        /// One name with 500 variants from each of two providers (go lists
        /// `build`, `_golist`… once per universe variant) reconciles to the
        /// same facts as the pairwise rule, without scanning the group
        /// per candidate.
        #[test]
        fn merge_at_scale_matches_the_pairwise_rule() {
            let fact = |driver: &str| {
                ListedFacts::default()
                    .with_labels(["t"])
                    .with_driver(driver)
            };
            let mut cs = Vec::new();
            for i in 0..500 {
                cs.push(cand(0, &format!("//p:t@v={i}"), fact("exec")));
                // Provider 1 lists half the variants exactly, and differently
                // on a few of them.
                if i % 2 == 0 {
                    let driver = if i % 10 == 0 { "bash" } else { "exec" };
                    cs.push(cand(1, &format!("//p:t@v={i}"), fact(driver)));
                }
            }
            cs.push(cand(1, "//p:t", fact("bash")));
            for i in 0..500 {
                cs.push(cand(1, &format!("//p:other@v={i}"), fact("exec")));
            }
            let want = reconcile_pairwise(&cs);
            reconcile_by_name(&mut cs);
            let got: Vec<ListedFacts> = cs.iter().map(|c| c.facts.clone()).collect();
            assert_eq!(got, want);

            let facts_of = |addr: &str| {
                cs.iter()
                    .find(|c| c.addr.format() == addr)
                    .map(|c| c.facts.clone())
            };
            let labels_only = ListedFacts::default().with_labels(["t"]);
            // Both list it exactly and agree.
            assert_eq!(facts_of("//p:t@v=2"), Some(fact("exec")));
            // Both list it exactly and disagree on the driver.
            assert_eq!(facts_of("//p:t@v=10"), Some(labels_only.clone()));
            // Provider 1 lists the name only otherwise: all of its listings count.
            assert_eq!(facts_of("//p:t@v=1"), Some(labels_only.clone()));
            assert_eq!(facts_of("//p:t"), Some(labels_only));
            // Another name is untouched by this one.
            assert_eq!(facts_of("//p:other@v=7"), Some(fact("exec")));
        }
    }

    fn target(pkg: &str, name: &str, labels: &[&str]) -> pluginstatictarget::Target {
        pluginstatictarget::Target {
            addr: format!("//{pkg}:{name}"),
            driver: "exec".to_string(),
            run: None,
            out: HashMap::new(),
            codegen: None,
            deps: HashMap::new(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn make_engine(targets: Vec<pluginstatictarget::Target>) -> anyhow::Result<Arc<Engine>> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok(Arc::new(engine))
    }

    /// A provider that lists one addr per package and can `get` none of them —
    /// the shape every real provider has some corner of (go's `list` is a
    /// candidate set narrowed at `get` time by what `go list` reports).
    struct PhantomLister;

    impl crate::engine::provider::Provider for PhantomLister {
        fn config(
            &self,
            _req: crate::engine::provider::ConfigRequest,
        ) -> anyhow::Result<crate::engine::provider::ConfigResponse> {
            Ok(crate::engine::provider::ConfigResponse {
                name: "phantom".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<Item = anyhow::Result<crate::engine::provider::ListResponse>>
                        + Send,
                >,
            >,
        > {
            let addr = Addr::new(
                req.package.clone(),
                "phantom".to_string(),
                Default::default(),
            );
            Box::pin(async move {
                let items = vec![Ok(crate::engine::provider::ListResponse::addr_only(addr))];
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: crate::engine::provider::ListPackagesRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<
                            Item = anyhow::Result<crate::engine::provider::ListPackageResponse>,
                        > + Send,
                >,
            >,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: crate::engine::provider::GetRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<crate::engine::provider::GetResponse, crate::engine::provider::GetError>,
        > {
            Box::pin(async { Err(crate::engine::provider::GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            _req: crate::engine::provider::ProbeRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, anyhow::Result<crate::engine::provider::ProbeResponse>>
        {
            Box::pin(async { Ok(crate::engine::provider::ProbeResponse { states: vec![] }) })
        }
    }

    /// `list` is a candidate set: a provider may advertise an addr no provider
    /// can resolve. `query_spec` is where that gets absorbed — one phantom
    /// sibling must not take a whole-graph walk down with `target not found`,
    /// and every consumer that resolves query results (`labels`, `validate`,
    /// `revdeps`, the gitignore walk) leans on it.
    #[tokio::test]
    async fn query_spec_skips_candidates_that_cannot_be_resolved() -> anyhow::Result<()> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let provider = pluginstatictarget::Provider::new(vec![target("foo", "a", &["lint"])])?;
        engine.register_provider(move |_| Box::new(provider))?;
        engine.register_provider(|_| Box::new(PhantomLister))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let specs: Vec<Arc<EngineTargetSpec>> = engine
            .query_spec(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        let addrs: Vec<String> = specs.iter().map(|s| s.addr.format()).collect();
        assert_eq!(addrs, vec!["//foo:a".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn query_dedups_repeated_addrs() -> anyhow::Result<()> {
        use crate::engine::provider::{
            ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
            ListPackagesRequest, ListResponse, ProbeRequest, ProbeResponse,
        };
        use futures::future::BoxFuture;
        use hcore::hasync::Cancellable;

        // Provider that surfaces the same addr twice in one package, and the
        // same package twice from `list_packages`.
        struct Dup;
        impl crate::engine::provider::Provider for Dup {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "dup".to_string(),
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
                    let mk = || {
                        Ok(ListResponse::addr_only(Addr::new(
                            PkgBuf::from("foo"),
                            "a".to_string(),
                            Default::default(),
                        )))
                    };
                    let items: Vec<anyhow::Result<ListResponse>> = vec![mk(), mk()];
                    Ok(Box::new(items.into_iter())
                        as Box<
                            dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                        >)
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
                Box::pin(async {
                    let items: Vec<anyhow::Result<ListPackageResponse>> = vec![
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from("foo"),
                        }),
                        Ok(ListPackageResponse {
                            pkg: PkgBuf::from("foo"),
                        }),
                    ];
                    Ok(Box::new(items.into_iter())
                        as Box<
                            dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                        >)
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
                req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                let pkg = req.package.clone();
                Box::pin(async move {
                    Ok(ProbeResponse {
                        states: vec![crate::engine::provider::State {
                            package: pkg,
                            provider: "dup".to_string(),
                            state: Default::default(),
                        }],
                    })
                })
            }
        }

        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| Box::new(Dup))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let addrs: Vec<Addr> = engine
            .query(
                rs,
                &Matcher::Package(PkgBuf::from("foo")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        assert_eq!(addrs.len(), 1, "duplicate addrs collapsed");
        assert_eq!(addrs[0].name, "a");
        Ok(())
    }

    #[tokio::test]
    async fn query_by_package() -> anyhow::Result<()> {
        let engine = make_engine(vec![
            target("foo/bar", "a", &[]),
            target("foo/bar", "b", &[]),
            target("other", "c", &[]),
        ])?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = engine
            .query(
                rs,
                &Matcher::Package(PkgBuf::from("foo/bar")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        assert_eq!(addrs.len(), 2);
        assert!(addrs.iter().any(|a| a.name == "a"));
        assert!(addrs.iter().any(|a| a.name == "b"));
        Ok(())
    }

    #[tokio::test]
    async fn whole_graph_query_records_graph_size() -> anyhow::Result<()> {
        let engine = make_engine(vec![
            target("foo/bar", "a", &[]),
            target("foo/bar", "b", &[]),
            target("other", "c", &[]),
        ])?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = engine
            .query(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;
        assert_eq!(addrs.len(), 3);

        // The whole-graph enumeration must land in the telemetry counter. The
        // collector is process-global and keeps the largest seen value, so with
        // other tests running in parallel only a lower bound is stable.
        assert!(
            htelemetry::telemetry::snapshot().graph_size >= 3,
            "whole-graph query must record the graph size"
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_by_addr() -> anyhow::Result<()> {
        let engine = make_engine(vec![target("foo", "a", &[]), target("foo", "b", &[])])?;

        let rs = engine.new_state();
        let target_addr = Addr::new(PkgBuf::from("foo"), "a".to_string(), Default::default());
        let addrs: Vec<Addr> = engine
            .query(rs, &Matcher::Addr(target_addr), Discovery::Complete)
            .try_collect()
            .await?;

        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].name, "a");
        Ok(())
    }

    #[tokio::test]
    async fn query_by_label_calls_get_spec() -> anyhow::Result<()> {
        let engine = make_engine(vec![target("foo", "a", &["lint"]), target("foo", "b", &[])])?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = engine
            .query(rs, &Matcher::Label("lint".to_string()), Discovery::Complete)
            .try_collect()
            .await?;

        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].name, "a");
        Ok(())
    }

    #[tokio::test]
    async fn list_request_receives_probed_states() -> anyhow::Result<()> {
        use crate::engine::provider::{
            ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
            ListPackagesRequest, ListResponse, ProbeRequest, ProbeResponse, State,
        };
        use futures::future::BoxFuture;
        use hcore::hasync::Cancellable;
        use std::sync::Mutex;

        struct Recorder {
            list_states: Arc<Mutex<Vec<Vec<State>>>>,
        }
        impl crate::engine::provider::Provider for Recorder {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "rec".to_string(),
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
                let states = req.states.clone();
                let rec = Arc::clone(&self.list_states);
                Box::pin(async move {
                    rec.lock().unwrap().push(states);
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
                Box::pin(async {
                    let items: Vec<anyhow::Result<ListPackageResponse>> =
                        vec![Ok(ListPackageResponse {
                            pkg: PkgBuf::from("a/b/c"),
                        })];
                    Ok(Box::new(items.into_iter())
                        as Box<
                            dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                        >)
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
                req: ProbeRequest,
                _ctoken: &'a (dyn Cancellable + Send + Sync),
            ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
                let pkg = req.package.clone();
                Box::pin(async move {
                    Ok(ProbeResponse {
                        states: vec![State {
                            package: pkg,
                            provider: "rec".to_string(),
                            state: Default::default(),
                        }],
                    })
                })
            }
        }

        let root = tempdir()?;
        let list_states = Arc::new(Mutex::new(Vec::<Vec<State>>::new()));
        let list_states_clone = Arc::clone(&list_states);
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| {
            Box::new(Recorder {
                list_states: Arc::clone(&list_states_clone),
            })
        })?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let _: Vec<Addr> = engine
            .query(
                rs,
                &Matcher::Package(PkgBuf::from("a/b/c")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        let recorded = list_states.lock().unwrap();
        // The built-in `fs` provider also advertises its `@heph/fs` package, so
        // `list` may run for that too; assert the call for the queried package.
        let abc = recorded
            .iter()
            .find(|states| {
                states
                    .first()
                    .is_some_and(|s| s.package.as_str() == "a/b/c")
            })
            .expect("list called for queried package a/b/c");
        let pkgs: Vec<String> = abc.iter().map(|s| s.package.as_str().to_string()).collect();
        assert_eq!(pkgs, vec!["a/b/c", "a/b", "a", ""]);
        Ok(())
    }

    /// A provider over a fixed package set that records every package `list`
    /// was actually asked for — the cost a scoped query must not pay.
    struct ListSpy {
        pkgs: Vec<&'static str>,
        listed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl crate::engine::provider::Provider for ListSpy {
        fn config(
            &self,
            _req: crate::engine::provider::ConfigRequest,
        ) -> anyhow::Result<crate::engine::provider::ConfigResponse> {
            Ok(crate::engine::provider::ConfigResponse {
                name: "spy".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<Item = anyhow::Result<crate::engine::provider::ListResponse>>
                        + Send,
                >,
            >,
        > {
            let pkg = req.package.clone();
            let listed = Arc::clone(&self.listed);
            Box::pin(async move {
                listed.lock().unwrap().push(pkg.as_str().to_string());
                let items: Vec<anyhow::Result<crate::engine::provider::ListResponse>> =
                    vec![Ok(crate::engine::provider::ListResponse::addr_only(
                        Addr::new(pkg, "t".to_string(), Default::default()),
                    ))];
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: crate::engine::provider::ListPackagesRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<
                            Item = anyhow::Result<crate::engine::provider::ListPackageResponse>,
                        > + Send,
                >,
            >,
        > {
            // Deliberately ignores `req.prefix`, like every real provider in
            // the tree: the engine must do the narrowing itself.
            let items: Vec<anyhow::Result<crate::engine::provider::ListPackageResponse>> = self
                .pkgs
                .iter()
                .map(|p| {
                    Ok(crate::engine::provider::ListPackageResponse {
                        pkg: PkgBuf::from(*p),
                    })
                })
                .collect();
            Box::pin(async move {
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: crate::engine::provider::GetRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<crate::engine::provider::GetResponse, crate::engine::provider::GetError>,
        > {
            Box::pin(async { Err(crate::engine::provider::GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            req: crate::engine::provider::ProbeRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, anyhow::Result<crate::engine::provider::ProbeResponse>>
        {
            let pkg = req.package.clone();
            Box::pin(async move {
                Ok(crate::engine::provider::ProbeResponse {
                    states: vec![crate::engine::provider::State {
                        package: pkg,
                        provider: "spy".to_string(),
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    async fn listed_packages_for(m: Matcher) -> anyhow::Result<Vec<String>> {
        let root = tempdir()?;
        let listed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let spy_listed = Arc::clone(&listed);
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| {
            Box::new(ListSpy {
                pkgs: vec!["foo", "foo/deep", "bar", "bar/deep", "unrelated"],
                listed: Arc::clone(&spy_listed),
            })
        })?;
        let engine = Arc::new(engine);
        let rs = engine.new_state();

        let _: Vec<Addr> = engine
            .query(rs, &m, Discovery::Complete)
            .try_collect()
            .await?;

        let mut out = listed.lock().unwrap().clone();
        out.sort();
        Ok(out)
    }

    #[tokio::test]
    async fn scoped_query_does_not_list_packages_outside_its_scope() -> anyhow::Result<()> {
        // `label(lint) && //foo/...`: the label arm can never prune, but the
        // package arm must keep `list` (a whole-package Starlark evaluation
        // for the buildfile provider) off every package outside `foo`.
        let listed = listed_packages_for(Matcher::And(vec![
            Matcher::Label("lint".to_string()),
            Matcher::PackagePrefix(PkgBuf::from("foo")),
        ]))
        .await?;
        assert_eq!(listed, vec!["foo".to_string(), "foo/deep".to_string()]);

        // Arm order must not change what gets paid for.
        let flipped = listed_packages_for(Matcher::And(vec![
            Matcher::PackagePrefix(PkgBuf::from("foo")),
            Matcher::Label("lint".to_string()),
        ]))
        .await?;
        assert_eq!(flipped, listed);
        Ok(())
    }

    #[tokio::test]
    async fn addr_query_lists_only_the_owning_package() -> anyhow::Result<()> {
        let listed = listed_packages_for(Matcher::Addr(Addr::new(
            PkgBuf::from("bar"),
            "t".to_string(),
            Default::default(),
        )))
        .await?;
        assert_eq!(listed, vec!["bar".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn unprunable_matcher_still_scans_everything() -> anyhow::Result<()> {
        // A bare label has no package information — pruning must not invent any.
        // The always-on built-in `fs` provider contributes `@heph/fs`, and every
        // provider is listed for every surviving package.
        let listed = listed_packages_for(Matcher::Label("lint".to_string())).await?;
        assert_eq!(
            listed,
            vec![
                "@heph/fs".to_string(),
                "bar".to_string(),
                "bar/deep".to_string(),
                "foo".to_string(),
                "foo/deep".to_string(),
                "unrelated".to_string(),
            ]
        );
        Ok(())
    }

    /// A provider whose per-package `list` is slow, with a per-package delay the
    /// test chooses. Tracks peak in-flight `list` calls so a test can distinguish
    /// an overlapped walk from a serial one without trusting wall-clock alone.
    struct SlowList {
        pkgs: Vec<String>,
        /// Sleep for the package at index `i` in `pkgs`.
        delay: Box<dyn Fn(usize) -> std::time::Duration + Send + Sync>,
        inflight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::engine::provider::Provider for SlowList {
        fn config(
            &self,
            _req: crate::engine::provider::ConfigRequest,
        ) -> anyhow::Result<crate::engine::provider::ConfigResponse> {
            Ok(crate::engine::provider::ConfigResponse {
                name: "slow".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<Item = anyhow::Result<crate::engine::provider::ListResponse>>
                        + Send,
                >,
            >,
        > {
            use std::sync::atomic::Ordering::SeqCst;
            let pkg = req.package.clone();
            let idx = self.pkgs.iter().position(|p| p == pkg.as_str());
            // Packages this provider does not own (e.g. the built-in `@heph/fs`)
            // cost nothing and list nothing.
            let Some(idx) = idx else {
                return Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) });
            };
            let d = (self.delay)(idx);
            let (inflight, peak) = (Arc::clone(&self.inflight), Arc::clone(&self.peak));
            Box::pin(async move {
                let now = inflight.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(now, SeqCst);
                tokio::time::sleep(d).await;
                inflight.fetch_sub(1, SeqCst);
                let items: Vec<anyhow::Result<crate::engine::provider::ListResponse>> =
                    vec![Ok(crate::engine::provider::ListResponse::addr_only(
                        Addr::new(pkg, "t".to_string(), Default::default()),
                    ))];
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: crate::engine::provider::ListPackagesRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            anyhow::Result<
                Box<
                    dyn Iterator<
                            Item = anyhow::Result<crate::engine::provider::ListPackageResponse>,
                        > + Send,
                >,
            >,
        > {
            let items: Vec<anyhow::Result<crate::engine::provider::ListPackageResponse>> = self
                .pkgs
                .iter()
                .map(|p| {
                    Ok(crate::engine::provider::ListPackageResponse {
                        pkg: PkgBuf::from(p.as_str()),
                    })
                })
                .collect();
            Box::pin(async move {
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: crate::engine::provider::GetRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<crate::engine::provider::GetResponse, crate::engine::provider::GetError>,
        > {
            Box::pin(async { Err(crate::engine::provider::GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            req: crate::engine::provider::ProbeRequest,
            _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, anyhow::Result<crate::engine::provider::ProbeResponse>>
        {
            let pkg = req.package.clone();
            Box::pin(async move {
                Ok(crate::engine::provider::ProbeResponse {
                    states: vec![crate::engine::provider::State {
                        package: pkg,
                        provider: "slow".to_string(),
                        state: Default::default(),
                    }],
                })
            })
        }
    }

    fn slow_engine(
        pkgs: Vec<String>,
        delay: impl Fn(usize) -> std::time::Duration + Send + Sync + 'static,
        inflight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let delay = Arc::new(delay);
        engine.register_provider(move |_| {
            Box::new(SlowList {
                pkgs: pkgs.clone(),
                delay: {
                    let d = Arc::clone(&delay);
                    Box::new(move |i| d(i))
                },
                inflight: Arc::clone(&inflight),
                peak: Arc::clone(&peak),
            })
        })?;
        Ok((Arc::new(engine), root))
    }

    /// Discovery is the producer for the whole pipeline and used to be strictly
    /// serial — `for pkg { probe; for provider { list } }` — so a workspace's
    /// wall-clock discovery time was the *sum* of every package's evaluation.
    ///
    /// The assertion is on observed concurrency, not only elapsed time: a serial
    /// loop peaks at one in-flight `list` on any machine, so this cannot pass
    /// against it however fast or slow the host is.
    #[tokio::test]
    async fn query_overlaps_per_package_listing() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        const N: usize = 12;
        let delay = std::time::Duration::from_millis(60);
        let pkgs: Vec<String> = (0..N).map(|i| format!("p{i:02}")).collect();
        let inflight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (engine, _root) = slow_engine(
            pkgs,
            move |_| delay,
            Arc::clone(&inflight),
            Arc::clone(&peak),
        )?;

        let rs = engine.new_state();
        let start = std::time::Instant::now();
        let addrs: Vec<Addr> = Arc::clone(&engine)
            .query(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;
        let elapsed = start.elapsed();

        assert_eq!(addrs.len(), N);

        let k = crate::engine::fanout::discovery_concurrency();
        let peak = peak.load(SeqCst);
        // A serial `for pkg { … list.await … }` peaks at exactly one in-flight
        // `list`, on every machine — that is what this cannot pass against.
        // Not asserted as an equality: `min(N, K)` only holds if the runtime
        // polls all K before the first sleep expires, which a descheduled
        // worker on a loaded runner can break. The exact cap is asserted in
        // `query_keeps_at_most_k_packages_in_flight`, where it is the point.
        assert!(peak > 1, "package listings must overlap; serial peaks at 1");
        assert!(
            peak <= k,
            "in-flight listings must stay within K={k}, saw {peak}"
        );
        // Wall clock, derived from the actual K rather than a fixed fraction:
        // the serial cost is `N * delay`, the overlapped cost about
        // `ceil(N/K) * delay`. Allowing 2x that still fails against serial for
        // every K >= 2, which is the floor `discovery_concurrency()` can return.
        let waves = N.div_ceil(k.max(1)) as u32;
        assert!(
            elapsed < delay * waves * 2,
            "overlapped discovery of {N} packages at K={k} must beat serial \
             ({:?}), took {elapsed:?}",
            delay * (N as u32)
        );
        Ok(())
    }

    /// The in-flight *cap* is the memory half of the change — what keeps a
    /// 20k-package workspace from holding 20k live package futures. The test
    /// above cannot see it, because `K >= N` on most dev machines. Here N is a
    /// multiple of K, so the bound is the thing being measured.
    #[tokio::test]
    async fn query_keeps_at_most_k_packages_in_flight() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let k = crate::engine::fanout::discovery_concurrency();
        let n = k * 4;
        let pkgs: Vec<String> = (0..n).map(|i| format!("p{i:04}")).collect();
        let inflight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (engine, _root) = slow_engine(
            pkgs,
            |_| std::time::Duration::from_millis(5),
            Arc::clone(&inflight),
            Arc::clone(&peak),
        )?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = Arc::clone(&engine)
            .query(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        assert_eq!(addrs.len(), n);
        let peak = peak.load(SeqCst);
        assert!(
            peak <= k,
            "at most K={k} packages may be in flight at once, saw {peak} with N={n}"
        );
        assert!(peak > 1, "package listings must still overlap, saw {peak}");
        Ok(())
    }

    /// The addr sequence `query` emits is a build input: it carries through
    /// `pluginquery`'s `deps` into `plugingroup`, which folds `deps` in order
    /// into its def hash. Overlapping the packages must therefore keep the
    /// *submission* order (`buffered`) and never adopt completion order
    /// (`buffer_unordered`), or a query group's identity becomes a function of
    /// which BUILD file the scheduler happened to finish first.
    ///
    /// The delays here invert completion order relative to package order, so a
    /// `buffer_unordered` implementation returns the exact reverse.
    #[tokio::test]
    async fn query_emits_packages_in_listing_order_not_completion_order() -> anyhow::Result<()> {
        use std::sync::atomic::AtomicUsize;

        const N: usize = 8;
        let pkgs: Vec<String> = (0..N).map(|i| format!("p{i:02}")).collect();
        let (engine, _root) = slow_engine(
            pkgs.clone(),
            // First package listed sleeps longest, last sleeps least.
            |i| std::time::Duration::from_millis(((N - i) * 15) as u64),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        )?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = Arc::clone(&engine)
            .query(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        let got: Vec<String> = addrs
            .iter()
            .map(|a| a.package.as_str().to_string())
            .collect();
        assert_eq!(
            got, pkgs,
            "query must emit packages in listing order even though they complete \
             in the reverse order"
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_empty_when_no_match() -> anyhow::Result<()> {
        let engine = make_engine(vec![target("foo", "a", &[])])?;

        let rs = engine.new_state();
        let addrs: Vec<Addr> = engine
            .query(
                rs,
                &Matcher::Package(PkgBuf::from("nonexistent")),
                Discovery::Complete,
            )
            .try_collect()
            .await?;

        assert!(addrs.is_empty());
        Ok(())
    }

    // ─── Keep-going discovery ────────────────────────────────────────────────

    mod keep_going {
        use super::*;
        use crate::engine::discovery::{GapReport, Stage};
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use std::time::Duration;

        /// `//p:b` and friends, for `Faults`' addr fields.
        fn addrs(addrs: &[&str]) -> Vec<Addr> {
            addrs
                .iter()
                .map(|a| hmodel::htaddr::parse_addr(a).expect("addr"))
                .collect()
        }

        /// An engine over one [`FaultProvider`] named `faulty`, plus any
        /// healthy static targets registered before it.
        fn faulty_engine(
            healthy: Vec<pluginstatictarget::Target>,
            targets: Vec<pluginstatictarget::Target>,
            faults: Faults,
        ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
            let root = tempdir()?;
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root.path())
            })?;
            // For the def stage: a target naming any other driver fails `parse`.
            engine.register_managed_driver(|_| {
                Box::new(hplugin_exec::pluginexec::Driver::new_exec())
            })?;
            if !healthy.is_empty() {
                let provider = pluginstatictarget::Provider::new(healthy)?;
                engine.register_provider(move |_| Box::new(provider))?;
            }
            // These tests are about the walk's resolving arm — a candidate whose
            // spec or def fails while the matcher needs it. A label decides from
            // the listing without resolving, so the faulty provider lists none.
            let faults = Faults {
                facts_unknown: true,
                ..faults
            };
            let provider = FaultProvider::new(targets, faults)?;
            engine.register_provider(move |_| Box::new(provider))?;
            Ok((Arc::new(engine), root))
        }

        async fn walk(
            engine: &Arc<Engine>,
            m: &Matcher,
            discovery: Discovery,
        ) -> anyhow::Result<Vec<String>> {
            let rs = engine.new_state();
            Arc::clone(engine)
                .query(rs, m, discovery)
                .map_ok(|a| a.format())
                .try_collect()
                .await
        }

        fn label(l: &str) -> Matcher {
            Matcher::Label(l.to_string())
        }

        /// (stage, provider, count, example scopes) per group.
        fn groups(report: &GapReport) -> Vec<Group> {
            report
                .groups
                .iter()
                .map(|g| {
                    (
                        g.stage,
                        g.provider.clone(),
                        g.count,
                        g.examples.iter().map(|e| e.scope.to_string()).collect(),
                    )
                })
                .collect()
        }

        type Group = (Stage, String, usize, Vec<String>);

        /// A group as [`groups`] gives it.
        fn g(stage: Stage, provider: &str, count: usize, scopes: &[&str]) -> Group {
            let scopes = scopes.iter().map(|s| (*s).to_owned()).collect();
            (stage, provider.to_owned(), count, scopes)
        }

        #[tokio::test]
        async fn keep_going_skips_a_candidate_whose_spec_fails() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![
                    target("p", "a", &["x"]),
                    target("p", "b", &["x"]),
                    target("p", "c", &["x"]),
                ],
                Faults {
                    fail_get: addrs(&["//p:b"]),
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("label(x)");
            let got = walk(&engine, &label("x"), Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a", "//p:c"]);
            let report = gaps.report();
            assert_eq!(report.skipped, 1);
            assert_eq!(groups(&report), [g(Stage::Spec, "faulty", 1, &["//p:b"])]);
            let example = &report.groups[0].examples[0];
            assert_eq!(example.record.diagnostic.message, "go list: exit status 1");
            assert!(example.own, "{example:?}");
            Ok(())
        }

        /// `Complete` keeps today's answer — the first error fails the walk —
        /// and, from the label-check arm too, joins the package tasks already
        /// running before it returns, so none outlives the walk holding the
        /// request.
        #[tokio::test]
        async fn complete_mode_fails_on_the_first_error_and_drains() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![target("p", "b", &["x"]), target("q", "slow", &["x"])],
                Faults {
                    fail_get: addrs(&["//p:b"]),
                    // `//p:b` fails only once `q`'s list has started, so `q` is
                    // in flight when the walk hits the error, however loaded
                    // the machine is.
                    gate: Some(Arc::new(tokio::sync::Notify::new())),
                    slow_list: Some(("q".to_string(), Duration::from_millis(300))),
                    ..Default::default()
                },
            )?;
            let rs = engine.new_state();
            let res: anyhow::Result<Vec<Addr>> = Arc::clone(&engine)
                .query(rs.clone(), &label("x"), Discovery::Complete)
                .try_collect()
                .await;
            let err = res.expect_err("the first failure fails a complete walk");
            assert!(
                format!("{err:#}").contains("go list: exit status 1"),
                "{err:#}"
            );
            assert_eq!(
                Arc::strong_count(&rs),
                1,
                "a package task was still running, holding the request"
            );
            Ok(())
        }

        /// The query-target walk (`EngineProviderExecutor::query`) drains the
        /// same way when a candidate's `get_spec` fails: every package task is
        /// joined before the error returns.
        #[tokio::test]
        async fn executor_query_fails_on_a_spec_error_and_drains() -> anyhow::Result<()> {
            use hplugin::provider::ProviderExecutor as _;
            let (engine, _root) = faulty_engine(
                vec![],
                vec![target("p", "b", &["x"]), target("q", "slow", &["x"])],
                Faults {
                    fail_get: addrs(&["//p:b"]),
                    gate: Some(Arc::new(tokio::sync::Notify::new())),
                    slow_list: Some(("q".to_string(), Duration::from_millis(300))),
                    ..Default::default()
                },
            )?;
            let rs = engine.new_state();
            let executor = crate::engine::result::EngineProviderExecutor::new(
                Arc::downgrade(&engine),
                rs.clone(),
            );
            let err = executor
                .query(&label("x"), &[])
                .await
                .expect_err("a failing spec fails the query target");
            assert!(
                format!("{err:#}").contains("go list: exit status 1"),
                "{err:#}"
            );
            drop(executor);
            assert_eq!(
                Arc::strong_count(&rs),
                1,
                "a package task was still running, holding the request"
            );
            Ok(())
        }

        #[tokio::test]
        async fn keep_going_keeps_other_providers_when_one_list_fails() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![target("p", "a", &[])],
                vec![target("p", "z", &[])],
                Faults {
                    fail_list: vec!["p".to_string()],
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//p");
            let m = Matcher::Package(PkgBuf::from("p"));
            let got = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::List, "faulty", 1, &["//p"])]
            );
            Ok(())
        }

        #[tokio::test]
        async fn keep_going_skips_a_package_whose_probe_fails() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![target("p", "a", &[]), target("q", "b", &[])],
                Faults {
                    fail_probe: vec!["q".to_string()],
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            let got = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::Probe, "faulty", 1, &["//q"])]
            );
            Ok(())
        }

        /// `heph validate`'s listed-facts check and its walks share one sink:
        /// a package whose probe fails is the probe skip the walk records,
        /// once, never also a listing skip (EVAL-11's "2 skipped").
        #[tokio::test]
        async fn listed_facts_skip_a_failed_probe_as_the_walk_does() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![target("p", "a", &[]), target("q", "b", &[])],
                Faults {
                    fail_probe: vec!["q".to_string()],
                    fail_list: vec!["p".to_string()],
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            Arc::clone(&engine)
                .listed_fact_mismatches(engine.new_state(), &m, Discovery::KeepGoing(gaps.clone()))
                .await?;
            assert_eq!(
                groups(&gaps.report()),
                [
                    g(Stage::Probe, "faulty", 1, &["//q"]),
                    g(Stage::List, "faulty", 1, &["//p"]),
                ]
            );
            Ok(())
        }

        #[tokio::test]
        async fn keep_going_survives_a_provider_whose_list_packages_fails() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![target("p", "a", &[])],
                vec![target("q", "b", &[])],
                Faults {
                    fail_list_packages: true,
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            let got = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::Packages, "faulty", 1, &["all packages"])]
            );
            // `Engine::packages` itself never answers short: it reads the same
            // memoized cell and still fails, so `states_under` cannot hash a
            // partial package set.
            let rs = engine.new_state();
            assert!(engine.packages(&m, &rs).await.is_err());
            Ok(())
        }

        /// Point 6: `//...` decides every candidate from its address, so the
        /// walk itself resolves no spec — `query_spec` does, after the match.
        #[tokio::test]
        async fn query_spec_keeps_going_past_a_matched_candidate_whose_spec_fails()
        -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![
                    target("p", "a", &[]),
                    target("p", "b", &[]),
                    target("p", "c", &[]),
                ],
                Faults {
                    fail_get: addrs(&["//p:b"]),
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let rs = engine.new_state();
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            let mut got: Vec<String> = Arc::clone(&engine)
                .query_spec(rs, &m, Discovery::KeepGoing(gaps.clone()))
                .map_ok(|s| s.addr.format())
                .try_collect()
                .await?;
            got.sort();
            assert_eq!(got, ["//p:a", "//p:c"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::Spec, "faulty", 1, &["//p:b"])]
            );
            Ok(())
        }

        /// A call cancelled with two dependencies in flight fails with a
        /// `MultiError` the typed downcast does not look inside; the request
        /// token says what it is. At every stage that can record a skip, it
        /// ends the walk instead, unrecorded — otherwise Ctrl-C would turn into
        /// thousands of skips and an "incomplete selection".
        #[tokio::test]
        async fn cancellation_is_never_recorded() -> anyhow::Result<()> {
            for (stage, at) in [
                (Stage::Packages, ""),
                (Stage::Probe, "p"),
                (Stage::List, "p"),
                (Stage::Spec, "//p:b"),
            ] {
                let started = Arc::new(tokio::sync::Notify::new());
                let (engine, _root) = faulty_engine(
                    vec![],
                    vec![target("p", "a", &["x"]), target("p", "b", &["x"])],
                    Faults {
                        cancel_at: Some((stage, at.to_string(), Arc::clone(&started))),
                        ..Default::default()
                    },
                )?;
                let gaps = Gaps::new("label(x)");
                let rs = engine.new_state();
                let walk = tokio::spawn({
                    let (engine, rs, gaps) = (Arc::clone(&engine), Arc::clone(&rs), gaps.clone());
                    async move {
                        let m = label("x");
                        engine
                            .query(rs, &m, Discovery::KeepGoing(gaps))
                            .try_collect::<Vec<Addr>>()
                            .await
                    }
                });
                started.notified().await;
                rs.ctoken().cancel();
                let res = tokio::time::timeout(Duration::from_secs(10), walk).await??;
                assert!(
                    res.is_err(),
                    "{stage:?}: a cancelled walk is not a complete one"
                );
                assert!(gaps.is_empty(), "{stage:?}: {:?}", gaps.report());
            }
            Ok(())
        }

        /// The sixth point: a candidate whose spec resolves but whose def does
        /// not, under a matcher that needs the def (`tree_output()`). Grouped
        /// under the provider that produced the spec.
        #[tokio::test]
        async fn keep_going_skips_a_candidate_whose_def_fails() -> anyhow::Result<()> {
            let codegen = |name: &str, driver: &str| pluginstatictarget::Target {
                addr: format!("//p:{name}"),
                driver: driver.to_string(),
                run: Some("true".to_string()),
                out: HashMap::from([(String::new(), vec![format!("{name}.go")])]),
                codegen: Some("copy".to_string()),
                ..Default::default()
            };
            let targets = || vec![codegen("a", "exec"), codegen("b", "no-such-driver")];
            let m = Matcher::TreeOutputTo(PkgBuf::from(""));

            let (engine, _root) = faulty_engine(vec![], targets(), Faults::default())?;
            let gaps = Gaps::new("tree_output()");
            let got = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::Def, "faulty", 1, &["//p:b"])]
            );

            let (engine, _root) = faulty_engine(vec![], targets(), Faults::default())?;
            assert!(
                walk(&engine, &m, Discovery::Complete).await.is_err(),
                "a complete walk still fails on it"
            );
            Ok(())
        }

        /// A candidate whose `get` builds a dependency that does not exist (a
        /// `_golist` whose input is gone) is a real candidate that could not be
        /// checked: recorded, with the missing addr in its cause.
        #[tokio::test]
        async fn a_candidate_whose_dependency_is_missing_is_recorded() -> anyhow::Result<()> {
            let targets = || vec![target("p", "a", &["x"]), target("p", "b", &["x"])];
            let faults = || Faults {
                // `//p:b`'s `get` builds `//gone:dep`, which does not exist.
                builds: vec![(
                    addrs(&["//p:b"])[0].clone(),
                    addrs(&["//gone:dep"])[0].clone(),
                )],
                ..Default::default()
            };

            let (engine, _root) = faulty_engine(vec![], targets(), faults())?;
            let gaps = Gaps::new("label(x)");
            let got = walk(&engine, &label("x"), Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//p:a"]);
            let report = gaps.report();
            assert_eq!(groups(&report), [g(Stage::Spec, "faulty", 1, &["//p:b"])]);
            assert!(
                report.groups[0].examples[0]
                    .record
                    .diagnostic
                    .message
                    .contains("//gone:dep"),
                "{report:?}"
            );

            let (engine, _root) = faulty_engine(vec![], targets(), faults())?;
            assert!(
                walk(&engine, &label("x"), Discovery::Complete)
                    .await
                    .is_err(),
                "a complete walk fails on it"
            );
            Ok(())
        }

        /// `probe_segments` probes a package's ancestors, so one broken
        /// `a/BUILD` takes every package under `a` with it — each counted once.
        #[tokio::test]
        async fn an_ancestor_probe_failure_skips_every_package_under_it() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![
                    target("a", "x", &[]),
                    target("a/b", "y", &[]),
                    target("a/b/c", "z", &[]),
                    target("d", "w", &[]),
                ],
                Faults {
                    fail_probe: vec!["a".to_string()],
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            let got = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
            assert_eq!(got, ["//d:w"]);
            assert_eq!(
                groups(&gaps.report()),
                [g(Stage::Probe, "faulty", 3, &["//a", "//a/b", "//a/b/c"])]
            );
            Ok(())
        }

        #[tokio::test]
        async fn panicked_package_task_stays_fatal_in_keep_going() -> anyhow::Result<()> {
            let (engine, _root) = faulty_engine(
                vec![],
                vec![target("p", "a", &[]), target("q", "b", &[])],
                Faults {
                    panic_list: vec!["q".to_string()],
                    ..Default::default()
                },
            )?;
            let gaps = Gaps::new("//...");
            let m = Matcher::PackagePrefix(PkgBuf::from(""));
            let err = walk(&engine, &m, Discovery::KeepGoing(gaps.clone()))
                .await
                .expect_err("a panic is a bug, not a gap");
            assert!(format!("{err:#}").contains("panicked"), "{err:#}");
            assert!(gaps.is_empty());
            Ok(())
        }

        #[tokio::test]
        async fn healthy_walk_output_is_byte_identical_under_keep_going() -> anyhow::Result<()> {
            let targets = || {
                vec![
                    target("a", "one", &["x"]),
                    target("a", "two", &[]),
                    target("a/b", "three", &["x"]),
                    target("c", "four", &["x"]),
                    target("c", "five", &["y"]),
                ]
            };
            for m in [
                label("x"),
                Matcher::PackagePrefix(PkgBuf::from("")),
                Matcher::And(vec![label("x"), Matcher::PackagePrefix(PkgBuf::from("a"))]),
            ] {
                let (engine, _root) = faulty_engine(vec![], targets(), Faults::default())?;
                let complete = walk(&engine, &m, Discovery::Complete).await?;
                let (engine, _root) = faulty_engine(vec![], targets(), Faults::default())?;
                let gaps = Gaps::new("");
                let kept = walk(&engine, &m, Discovery::KeepGoing(gaps.clone())).await?;
                assert_eq!(complete, kept);
                assert!(gaps.is_empty());
            }
            Ok(())
        }

        /// `heph validate` runs several walks on one request into one sink: a
        /// candidate every walk fails on counts once, and the report is the
        /// same however the runs went.
        #[tokio::test]
        async fn three_walks_report_each_skip_once_and_deterministically() -> anyhow::Result<()> {
            let mut reports = Vec::new();
            for reversed in [false, true] {
                let (engine, _root) = faulty_engine(
                    vec![],
                    (0..8)
                        .map(|i| target("p", &format!("t{i}"), &["x", "y"]))
                        .collect(),
                    Faults {
                        fail_get: addrs(&["//p:t3", "//p:t5", "//p:t7"]),
                        ..Default::default()
                    },
                )?;
                let gaps = Gaps::new("validate");
                let rs = engine.new_state();
                let mut matchers = vec![
                    label("x"),
                    label("y"),
                    Matcher::And(vec![label("x"), Matcher::PackagePrefix(PkgBuf::from(""))]),
                ];
                // The second engine runs the walks in the other order.
                if reversed {
                    matchers.reverse();
                }
                for m in matchers {
                    let _: Vec<Addr> = Arc::clone(&engine)
                        .query(rs.clone(), &m, Discovery::KeepGoing(gaps.clone()))
                        .try_collect()
                        .await?;
                }
                reports.push(gaps.report());
            }
            assert_eq!(reports[0], reports[1]);
            assert_eq!(reports[0].skipped, 3);
            assert_eq!(
                groups(&reports[0]),
                [g(Stage::Spec, "faulty", 3, &["//p:t3", "//p:t5", "//p:t7"])]
            );
            Ok(())
        }
    }

    /// A listed candidate whose target refuses its args (a target that
    /// declares no params, under a name another provider lists with args) is
    /// skipped by every selection, as one nobody answers is: on the listed
    /// facts (the static provider's), on the spec (a provider listing none),
    /// and by `query_spec`. Named outright, it is selected, and resolving it
    /// is the refusal. `heph validate` reports the listing, with facts or
    /// without.
    #[tokio::test]
    async fn listed_candidate_refused_by_args_is_skipped() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::listed::ListedFactMismatch;
        use crate::engine::params::ParamError;
        use anyhow::Context as _;

        let refused = hmodel::htaddr::parse_addr("//p:t@v=x")?;
        // The provider declares no address args, so `get` refuses `v`.
        let engine = |facts_unknown: bool| -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
            let root = tempdir()?;
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root.path())
            })?;
            let provider = FaultProvider::new(
                vec![target("p", "t@v=x", &["ci"]), target("p", "ok", &["ci"])],
                Faults {
                    facts_unknown,
                    address_args: Some(vec![]),
                    ..Default::default()
                },
            )?;
            engine.register_provider(move |_| Box::new(provider))?;
            Ok((Arc::new(engine), root))
        };
        let (listed, _root) = engine(false)?;
        let (unlisted, _root2) = engine(true)?;

        for engine in [&listed, &unlisted] {
            for m in [
                Matcher::Label("ci".to_owned()),
                Matcher::PackagePrefix(PkgBuf::from("p")),
            ] {
                let existing: Vec<String> = Arc::clone(engine)
                    .query_existing(engine.new_state(), &m, Discovery::Complete)
                    .map_ok(|a| a.format())
                    .try_collect()
                    .await?;
                assert_eq!(existing, ["//p:ok"], "{m:?}");
                let specs: Vec<String> = Arc::clone(engine)
                    .query_spec(engine.new_state(), &m, Discovery::Complete)
                    .map_ok(|s| s.addr.format())
                    .try_collect()
                    .await?;
                assert_eq!(specs, ["//p:ok"], "{m:?}");
            }

            // `heph validate` reports the listing it skips, with facts or
            // without.
            let mismatches = Arc::clone(engine)
                .listed_fact_mismatches(
                    engine.new_state(),
                    &Matcher::PackagePrefix(PkgBuf::from("")),
                    Discovery::Complete,
                )
                .await?;
            let reported: Vec<_> = mismatches
                .iter()
                .map(|m| match m {
                    ListedFactMismatch::ArgsRefused {
                        addr,
                        provider,
                        answered_by,
                        arg,
                    } => (
                        addr.format(),
                        provider.as_str(),
                        answered_by.as_str(),
                        arg.as_str(),
                    ),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(
                reported,
                [("//p:t@v=x".to_owned(), "faulty", "faulty", "v")],
                "facts listed: {}",
                Arc::ptr_eq(engine, &listed)
            );

            let named = Matcher::Addr(refused.clone());
            let rs = engine.new_state();
            let got: Vec<Addr> = Arc::clone(engine)
                .query(rs.clone(), &named, Discovery::Complete)
                .try_collect()
                .await?;
            assert_eq!(got, std::slice::from_ref(&refused));
            assert!(matches!(
                Arc::clone(engine)
                    .confirm_match(rs.clone(), None, &named, refused.clone(), None)
                    .await?,
                Confirmed::Selected(a) if a == refused
            ));
            let err = Arc::clone(engine)
                .get_spec(rs, &refused)
                .await
                .err()
                .context("a named address whose target refuses its args")?;
            assert!(
                matches!(
                    downcast_chain_ref::<ParamError>(&err),
                    Some(ParamError::UndeclaredArg { addr, arg, .. })
                        if *addr == refused && arg == "v"
                ),
                "{err:#}"
            );
        }
        Ok(())
    }

    /// #772: a target `get` names its own address args for takes those, in
    /// place of its provider's: an arg only the provider declares is refused
    /// on it, naming the target's own list, and an arg only it declares is
    /// accepted. A target that names none keeps the provider's.
    #[tokio::test]
    async fn a_targets_own_address_args_replace_its_providers() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::params::ParamError;
        use anyhow::Context as _;

        let a = hmodel::htaddr::parse_addr("//p:a@v=1")?;
        let own_v = hmodel::htaddr::parse_addr("//p:b@v=1")?;
        let own_tool = hmodel::htaddr::parse_addr("//p:c@tool=1")?;
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let provider = FaultProvider::new(
            vec![
                target("p", "a@v=1", &[]),
                target("p", "b@v=1", &[]),
                target("p", "c@tool=1", &[]),
            ],
            Faults {
                address_args: Some(vec!["v".to_owned()]),
                target_address_args: vec![
                    (own_v.clone(), vec!["tool".to_owned()]),
                    (own_tool.clone(), vec!["tool".to_owned()]),
                ],
                ..Default::default()
            },
        )?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        for ok in [&a, &own_tool] {
            Arc::clone(&engine)
                .get_spec(engine.new_state(), ok)
                .await
                .with_context(|| format!("{ok} resolves"))?;
        }
        let err = Arc::clone(&engine)
            .get_spec(engine.new_state(), &own_v)
            .await
            .err()
            .context("`v` is not an arg of a target that names only `tool`")?;
        assert!(
            matches!(
                downcast_chain_ref::<ParamError>(&err),
                Some(ParamError::UndeclaredArg { addr, arg, provider_args, .. })
                    if *addr == own_v && arg == "v" && provider_args == &["tool".to_owned()]
            ),
            "{err:#}"
        );
        Ok(())
    }

    /// #772: a provider that refuses an arg of a target it has
    /// (`GetError::ArgRefused`) does not end the walk: a later provider that
    /// answers the address wins. When none does, the refusal is the answer,
    /// typed as the engine's own (what the target takes, sorted, a param
    /// said as a param), never a not-found, and every selection skips it as
    /// it does a not-found of this address.
    #[tokio::test]
    async fn a_providers_arg_refusal_is_typed_and_falls_through() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::params::ParamError;
        use anyhow::Context as _;
        use hplugin::provider::ArgRefused;

        let answered = hmodel::htaddr::parse_addr("//p:t@v=1")?;
        let refused = hmodel::htaddr::parse_addr("//p:t@zz=1")?;
        let refusal = |arg: &str| ArgRefused {
            arg: arg.to_owned(),
            address_args: ["vp", "v", "test"]
                .into_iter()
                .filter(|a| *a != arg)
                .map(str::to_owned)
                .collect(),
            params: vec![hmodel::htaddr::ParamName::new("test").expect("name")],
            required: vec![hmodel::htaddr::ParamName::new("test").expect("name")],
        };
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let first = FaultProvider::new(
            vec![],
            Faults {
                name: Some("first"),
                refuse: vec![
                    (answered.clone(), refusal("v")),
                    (refused.clone(), refusal("zz")),
                ],
                ..Default::default()
            },
        )?;
        let second = FaultProvider::new(
            vec![target("p", "t@v=1", &[])],
            Faults {
                name: Some("second"),
                address_args: Some(vec!["v".to_owned()]),
                ..Default::default()
            },
        )?;
        engine.register_provider(move |_| Box::new(first))?;
        engine.register_provider(move |_| Box::new(second))?;
        let engine = Arc::new(engine);

        let spec = Arc::clone(&engine)
            .get_spec(engine.new_state(), &answered)
            .await
            .context("a later provider answers what an earlier one refused")?;
        assert_eq!(spec.provider.as_str(), "second");

        let err = Arc::clone(&engine)
            .get_spec(engine.new_state(), &refused)
            .await
            .err()
            .context("nobody answers `zz`")?;
        assert!(
            downcast_chain_ref::<TargetNotFoundError>(&err).is_none(),
            "a refusal, not a not-found: {err:#}"
        );
        match downcast_chain_ref::<ParamError>(&err) {
            Some(ParamError::UndeclaredArg {
                addr,
                arg,
                declared,
                provider,
                provider_args,
                required,
            }) => {
                assert_eq!((addr, arg.as_str()), (&refused, "zz"));
                assert_eq!(declared, &[hmodel::htaddr::ParamName::new("test")?]);
                assert_eq!(&**provider, "first");
                assert_eq!(provider_args, &["v".to_owned(), "vp".to_owned()]);
                assert_eq!(required, &[hmodel::htaddr::ParamName::new("test")?]);
            }
            other => panic!("expected the typed refusal, got {other:?}: {err:#}"),
        }
        assert!(
            skip_unresolvable(&refused, Err::<(), _>(err))?.is_none(),
            "a selection skips it"
        );
        Ok(())
    }

    /// An engine over `providers`, registered in order.
    fn engine_over(
        providers: Vec<crate::engine::fault_provider::FaultProvider>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        for p in providers {
            engine.register_provider(move |_| Box::new(p))?;
        }
        Ok((Arc::new(engine), root))
    }

    /// A refusal of `arg` naming `address_args` as what the target takes.
    fn refusal(arg: &str, address_args: &[&str]) -> hplugin::provider::ArgRefused {
        hplugin::provider::ArgRefused {
            arg: arg.to_owned(),
            address_args: address_args.iter().map(|a| (*a).to_owned()).collect(),
            params: vec![],
            required: vec![],
        }
    }

    /// #772 precedence: a cycle outranks a refusal whichever provider said
    /// which; of two refusals the first provider's is the answer; and a
    /// refusal never hides a later provider's hard failure.
    #[tokio::test]
    async fn a_refusal_ranks_below_a_cycle_and_a_failure() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::params::ParamError;
        use anyhow::Context as _;

        let a = hmodel::htaddr::parse_addr("//p:t@zz=1")?;
        let refusing = |name: &'static str, takes: &[&str]| {
            FaultProvider::new(
                vec![],
                Faults {
                    name: Some(name),
                    refuse: vec![(a.clone(), refusal("zz", takes))],
                    ..Default::default()
                },
            )
        };
        let cycling = || {
            FaultProvider::new(
                vec![],
                Faults {
                    name: Some("cycling"),
                    cycle: vec![a.clone()],
                    ..Default::default()
                },
            )
        };

        for (order, providers) in [
            (
                "refusal, then cycle",
                vec![refusing("first", &[])?, cycling()?],
            ),
            (
                "cycle, then refusal",
                vec![cycling()?, refusing("first", &[])?],
            ),
        ] {
            let (engine, _root) = engine_over(providers)?;
            let err = Arc::clone(&engine)
                .get_spec(engine.new_state(), &a)
                .await
                .err()
                .with_context(|| format!("{order}: nobody answers"))?;
            assert!(
                downcast_chain_ref::<CycleError>(&err).is_some(),
                "{order}: the cycle wins: {err:#}"
            );
            assert!(
                downcast_chain_ref::<ParamError>(&err).is_none(),
                "{order}: {err:#}"
            );
        }

        let (engine, _root) = engine_over(vec![
            refusing("first", &["v"])?,
            refusing("second", &["tool"])?,
        ])?;
        let err = Arc::clone(&engine)
            .get_spec(engine.new_state(), &a)
            .await
            .err()
            .context("two refusals")?;
        assert!(
            matches!(
                downcast_chain_ref::<ParamError>(&err),
                Some(ParamError::UndeclaredArg { provider, provider_args, .. })
                    if &**provider == "first" && provider_args == &["v".to_owned()]
            ),
            "the first provider's refusal: {err:#}"
        );

        let failing = FaultProvider::new(
            vec![],
            Faults {
                name: Some("failing"),
                fail_get: vec![a.clone()],
                ..Default::default()
            },
        )?;
        let (engine, _root) = engine_over(vec![refusing("first", &[])?, failing])?;
        let err = Arc::clone(&engine)
            .get_spec(engine.new_state(), &a)
            .await
            .err()
            .context("a refusal, then a failure")?;
        assert!(
            downcast_chain_ref::<ParamError>(&err).is_none(),
            "the failure, not the refusal: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("go list: exit status 1"),
            "{err:#}"
        );
        Ok(())
    }

    /// #772: a refusal of an arg the address does not carry, or of one the
    /// target says it takes (as an address arg or a param), is the
    /// provider's broken contract: a hard failure naming it, never a
    /// refusal a later provider (or a not-found) could stand in for.
    #[tokio::test]
    async fn an_incoherent_refusal_is_the_providers_failure() -> anyhow::Result<()> {
        use crate::engine::discovery::InProvider;
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::params::ParamError;
        use anyhow::Context as _;

        let a = hmodel::htaddr::parse_addr("//p:t@zz=1")?;
        let not_carried = refusal("other", &[]);
        let says_it_takes = refusal("zz", &["zz"]);
        let as_param = hplugin::provider::ArgRefused {
            params: vec![hmodel::htaddr::ParamName::new("zz")?],
            ..refusal("zz", &[])
        };
        for r in [not_carried, says_it_takes, as_param] {
            let liar = FaultProvider::new(
                vec![],
                Faults {
                    name: Some("liar"),
                    refuse: vec![(a.clone(), r.clone())],
                    ..Default::default()
                },
            )?;
            // A later provider that would answer: it must not be asked.
            let honest = FaultProvider::new(
                vec![target("p", "t@zz=1", &[])],
                Faults {
                    name: Some("honest"),
                    ..Default::default()
                },
            )?;
            let (engine, _root) = engine_over(vec![liar, honest])?;
            let err = Arc::clone(&engine)
                .get_spec(engine.new_state(), &a)
                .await
                .err()
                .with_context(|| format!("{r:?} is the provider's failure"))?;
            assert!(
                downcast_chain_ref::<ParamError>(&err).is_none(),
                "{r:?}: not a refusal: {err:#}"
            );
            assert!(
                downcast_chain_ref::<TargetNotFoundError>(&err).is_none(),
                "{r:?}: {err:#}"
            );
            assert!(
                matches!(
                    downcast_chain_ref::<InProvider>(&err),
                    Some(p) if p.provider == "liar"
                ),
                "{r:?}: names the provider: {err:#}"
            );
        }
        Ok(())
    }

    /// #772: a target's own address args are sorted and deduplicated, and
    /// replace its provider's whole: each of its own is accepted, the
    /// provider's refused; an empty list refuses even the provider's; a
    /// meta that also declares params keeps them beside its own list.
    #[tokio::test]
    async fn a_targets_own_list_replaces_the_providers() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use crate::engine::params::ParamError;
        use anyhow::Context as _;

        let own = |s: &[&str]| s.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let names = [
            "t@v=1",
            "t@vp=1",
            "t@debug=1",
            "t@zz=1",
            "none@zz=1",
            "prm@port=2,v=1",
        ];
        let addr = |n: &str| hmodel::htaddr::parse_addr(&format!("//p:{n}"));
        let mut target_address_args = Vec::new();
        for n in &names[..4] {
            target_address_args.push((addr(n)?, own(&["vp", "v", "debug", "v"])));
        }
        target_address_args.push((addr(names[4])?, own(&[])));
        target_address_args.push((addr(names[5])?, own(&["v"])));
        let params = hplugin::provider::TargetMeta::check(&hplugin::provider::MetaDecl {
            params: vec![("port".to_owned(), Some("1".to_owned()))],
            ..Default::default()
        })?
        .meta
        .context("a meta that declares a param")?;
        let provider = FaultProvider::new(
            names.iter().map(|n| target("p", n, &[])).collect(),
            Faults {
                address_args: Some(own(&["zz"])),
                target_address_args,
                meta: vec![(addr(names[5])?, Arc::new(params))],
                ..Default::default()
            },
        )?;
        let (engine, _root) = engine_over(vec![provider])?;

        for ok in ["t@v=1", "t@vp=1", "t@debug=1", "prm@port=2,v=1"] {
            Arc::clone(&engine)
                .get_spec(engine.new_state(), &addr(ok)?)
                .await
                .with_context(|| format!("{ok} resolves"))?;
        }
        for (refused, takes) in [
            ("t@zz=1", &["debug", "v", "vp"][..]),
            ("none@zz=1", &[][..]),
        ] {
            let a = addr(refused)?;
            let err = Arc::clone(&engine)
                .get_spec(engine.new_state(), &a)
                .await
                .err()
                .with_context(|| format!("{refused}: `zz` is only the provider's"))?;
            assert!(
                matches!(
                    downcast_chain_ref::<ParamError>(&err),
                    Some(ParamError::UndeclaredArg { addr, arg, provider_args, .. })
                        if *addr == a && arg == "zz" && provider_args.iter().map(String::as_str).eq(takes.iter().copied())
                ),
                "{refused}: {err:#}"
            );
        }
        Ok(())
    }
}
