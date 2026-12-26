//! Refusing a dependency cycle before a build takes its target's lock.
//!
//! A build holds its target's gateway while it builds what only its run needs
//! (`runtime_deps`, a `${runtime_read://…}` producer, what a credential is
//! fetched with), so it waits for those targets' gateways in turn. That ends
//! only if the graph has no cycle. A cycle of hashed edges is met while the key
//! is computed, before any lock. One that needs an unhashed edge is not: each
//! run would meet it only once it had walked all the way round, and two runs
//! that entered it at different targets would each hold what the other waits
//! for, in two processes that cannot see each other's graph.
//!
//! **Credentials.** Which of its sources a credential uses is known only once
//! they are probed, and a cycle through one that is not used is no error. So
//! the request's dependency graph records no edge into a source here. Instead
//! the sources that could apply are walked, once per request, and only a build
//! that finds its own target in there has them probed, to follow the one that
//! applies. A source that cannot apply is never walked: one whose `when` does
//! not hold here, and one declared below a source that always applies. A
//! credential whose sources name no target (`auth.env`, a command on `PATH`)
//! cannot be part of a loop, and only its declaration is read.
//!
//! **A walk that waits for the build.** Resolving a target can take a build: a
//! provider may build one to answer a `get`. If that one uses the credential
//! being walked, directly or by way of another credential's walk, neither the
//! walk nor the build can end first. The build then goes on without that walk
//! ([`Engine::refuse_build_cycle`]). The walk itself is not cut short: the
//! build answers the `get`, and the walk goes on below it. So every build no
//! walk waits for still checks itself against each closure whole, and that is
//! where a loop such a build is part of is refused.
//!
//! What this cannot see is a loop that no build of either process checks:
//!
//! - in each of two processes, a walk waits for a build of a different target
//!   of the loop, and each of the two builds went on without that walk;
//!
//! or one that neither process has whole:
//!
//! - their environments choose different sources of the same credentials;
//! - they loaded different BUILD files. An edit that reverses an unhashed edge
//!   between their starts leaves one with `a → b` and the other with `b → a`,
//!   and each may hold the gateway the other waits for. Stopping either one
//!   ends it.

use crate::engine::Engine;
use crate::engine::credential::{is_credential_input, parse_for_fetch, parse_tool, tool_inputs};
use crate::engine::driver::targetdef::Input;
use crate::engine::expand::ExpandedInputs;
use crate::engine::request_state::{AddrKey, RequestState};
use anyhow::Context as _;
use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use hbuiltins::plugincredential::{DRIVER_NAME, SourceDecl};
use hcore::hmemoizer::{MemoizerCycleError, WaitCycle, find, look, unwrap_arc_err};
use hmodel::htaddr::Addr;
use hplugin::error::CycleError;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::sync::Arc;

/// Which of a credential's sources a walk follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sources {
    /// Every one that could apply here, probing none.
    Candidates,
    /// The one that applies here, which takes its probes.
    Used,
}

impl Engine {
    /// Fail with the cycle's `CycleError` if a build of `addr` could come to
    /// wait for `addr`, or for a target this request is building it for.
    /// `rs` is `addr`'s own frame.
    ///
    /// Walks what the build may resolve while it holds the lock: `addr`'s
    /// unhashed inputs, and everything below them. Its hashed inputs are
    /// settled by then, and one that has to be built again makes this check
    /// itself. Costs nothing for a target with no unhashed input.
    pub(crate) async fn refuse_build_cycle(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        let inputs = Arc::clone(self)
            .expanded_inputs_for(Arc::clone(rs), addr)
            .await
            .with_context(|| format!("list the inputs of {addr}"))?;
        let credentials = self.walk_inputs(rs, &inputs, |input| !input.hashed).await?;
        let mut closures: FuturesUnordered<_> = credentials
            .iter()
            // Under a provider that is building `addr` to answer that very
            // walk: waiting for the walk would wait for this build.
            .filter(|credential| !rs.under_closure_walk(credential))
            // The same through other walks or other builds shows only as a
            // wait that closes a cycle, which `look` gives up.
            .map(|credential| async move {
                let rank = enclose::enclose!((addr, credential) move || {
                    format!("{} {}", addr.format(), credential.format())
                });
                match look(rank, self.fetch_closure(rs, credential)).await {
                    Ok(closure) => anyhow::Ok(closure?.contains(addr).then_some(credential)),
                    Err(WaitCycle) => {
                        tracing::debug!(
                            %addr, %credential,
                            "cycle check: the credential's walk waits for this build, skipped"
                        );
                        Ok(None)
                    }
                }
            })
            .collect();
        while let Some(suspect) = closures.next().await {
            if let Some(suspect) = suspect? {
                // Follows every input of `addr`, so it settles the others too.
                return self.refuse_used_cycle(rs, addr, &inputs, suspect).await;
            }
        }
        Ok(())
    }

    /// Record the edge to each of `inputs` that `follow` keeps, which is where
    /// a cycle is refused, then walk below it. Returns the credentials met,
    /// each once.
    async fn walk_inputs(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        inputs: &ExpandedInputs,
        follow: impl Fn(&Input) -> bool,
    ) -> anyhow::Result<Arc<[Addr]>> {
        let mut credentials = Vec::new();
        let below = FuturesUnordered::new();
        for (input, def) in inputs.with_defs() {
            if !follow(input) {
                continue;
            }
            let dep = &input.r#ref.r#ref;
            if is_credential_input(input) {
                credentials.push(dep.clone());
                continue;
            }
            // Before the walk below waits on `dep`'s cell, which a cycle
            // would have wait on itself.
            rs.track_dep(dep).map_err(anyhow::Error::new)?;
            if !def.target_def.inputs.is_empty() {
                below.push(self.walk_below(rs, dep.clone()));
            }
        }
        let below: Vec<Arc<[Addr]>> = futures::TryStreamExt::try_collect(below).await?;
        Ok(union(credentials, below))
    }

    /// Walk every edge below `node`, once per request. Returns the credentials
    /// met.
    fn walk_below(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        node: Addr,
    ) -> BoxFuture<'static, anyhow::Result<Arc<[Addr]>>> {
        let (engine, rs) = (Arc::clone(self), rs.with_parent(node.clone()));
        Box::pin(async move {
            let key = (AddrKey(node.clone()), rs.is_speculative());
            rs.memoized(&rs.data.mem_build_graph, key, || {
                enclose::enclose!((engine, rs, node) move || async move {
                    let inputs = match Arc::clone(&engine)
                        .expanded_inputs_for(Arc::clone(&rs), &node)
                        .await
                    {
                        Ok(inputs) => inputs,
                        Err(e) if is_cycle(&e) || hplugin::error::is_cancelled(&e) => {
                            return Err(e);
                        }
                        // The build may never need `node`'s own inputs (it may
                        // be cached). If it does, resolving it reports this.
                        Err(e) => {
                            not_walked(&node, &e);
                            return Ok(Arc::default());
                        }
                    };
                    engine.walk_inputs(&rs, &inputs, |_| true).await
                })
            })
            .await
            .map_err(unwrap_arc_err)
        })
    }

    /// Everything a fetch of `credential` can reach through any source that
    /// could apply here, once per request: every consumer of the credential
    /// asks it about its own address, so it is walked whole.
    async fn fetch_closure(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
    ) -> anyhow::Result<Arc<FxHashSet<Addr>>> {
        rs.memoized(
            &rs.data.mem_fetch_closure,
            AddrKey(credential.clone()),
            || {
                enclose::enclose!((self => engine, rs, credential) move || async move {
                    let mut reached: FxHashSet<Addr> = FxHashSet::default();
                    let edges_of = |node: Addr| {
                        enclose::enclose!((engine, rs, credential) async move {
                            engine
                                .build_edges(&rs, &credential, &node, Sources::Candidates)
                                .await
                        })
                    };
                    let mut walking = FuturesUnordered::from_iter([edges_of(credential.clone())]);
                    while let Some(next) = walking.next().await {
                        for to in next? {
                            if reached.insert(to.clone()) {
                                walking.push(edges_of(to));
                            }
                        }
                    }
                    Ok(Arc::new(reached))
                })
            },
        )
        .await
        .map_err(unwrap_arc_err)
    }

    /// Fail if a build of `addr` comes back to `addr` through the sources that
    /// apply here. `suspect` is a credential one of whose sources does.
    async fn refuse_used_cycle(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        inputs: &ExpandedInputs,
        suspect: &Addr,
    ) -> anyhow::Result<()> {
        // Each node's predecessor on the first path to it, for the report.
        let mut via: FxHashMap<Addr, Addr> = FxHashMap::default();
        let mut queue = VecDeque::new();
        for (input, _) in inputs.with_defs().filter(|(i, _)| !i.hashed) {
            let to = &input.r#ref.r#ref;
            if via.insert(to.clone(), addr.clone()).is_none() {
                queue.push_back(to.clone());
            }
        }
        while let Some(node) = queue.pop_front() {
            for to in self.build_edges(rs, suspect, &node, Sources::Used).await? {
                if to == *addr {
                    let mut path = vec![to, node];
                    while let Some(prev) = path.last().and_then(|at| via.get(at)) {
                        let prev = prev.clone();
                        let closed = prev == *addr;
                        path.push(prev);
                        if closed {
                            break;
                        }
                    }
                    path.reverse();
                    return Err(CycleError { path }.into());
                }
                if !via.contains_key(&to) {
                    via.insert(to.clone(), node.clone());
                    queue.push_back(to);
                }
            }
        }
        Ok(())
    }

    /// What building `node`, or fetching it if it is a credential, can wait
    /// for. The edges of `node` itself are recorded, as resolving its inputs
    /// does; none from a credential into its sources is.
    ///
    /// `walking` is the credential the walk is for: a target a provider builds
    /// to answer it is told (`RequestState::for_closure_walk`).
    async fn build_edges(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        walking: &Addr,
        node: &Addr,
        sources: Sources,
    ) -> anyhow::Result<Vec<Addr>> {
        let unrooted = rs
            .for_closure_walk(walking)
            .upgrade()
            .ok_or_else(|| anyhow::Error::new(hplugin::error::CancelledError))?;
        let edges = async {
            let spec = Arc::clone(self).get_spec(unrooted.clone(), node).await?;
            if spec.driver == DRIVER_NAME {
                return self
                    .credential_edges(rs, &unrooted, node, &spec, sources)
                    .await;
            }
            let inputs = Arc::clone(self)
                .expanded_inputs_for(unrooted.with_parent(node.clone()), node)
                .await?;
            let to = inputs.with_defs().map(|(i, _)| i.r#ref.r#ref.clone());
            Ok(to.collect())
        };
        or_what_a_cycle_names(node, edges.await)
    }

    async fn credential_edges(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        unrooted: &Arc<RequestState>,
        credential: &Addr,
        spec: &hplugin::provider::TargetSpec,
        sources: Sources,
    ) -> anyhow::Result<Vec<Addr>> {
        let def = parse_for_fetch(spec).with_context(|| format!("credential {credential}"))?;
        // Resolved for whichever source applies.
        let mut edges: Vec<Addr> = self
            .deferred_refs(spec, &spec.driver)?
            .into_iter()
            .flat_map(|r| r.producers)
            .map(|p| p.addr.r#ref)
            .collect();
        let followed: Vec<&SourceDecl> = match sources {
            Sources::Candidates => self.candidate_sources(&def).collect(),
            Sources::Used => self
                .walk_chain(rs, credential, &def)
                .await?
                .iter()
                .find(|step| step.skipped.is_none())
                .and_then(|step| def.sources.get(step.index))
                .into_iter()
                .collect(),
        };
        for source in followed {
            for named in source.runner().into_iter().chain(source.target()) {
                edges.push(self.parse_credential_addr(named, credential)?);
            }
            for named in &source.credentials {
                edges.push(self.parse_credential_addr(named, credential)?);
            }
            let tools = source
                .tools()
                .iter()
                .map(|t| parse_tool(t, credential))
                .collect::<anyhow::Result<Vec<_>>>()?;
            if tools.is_empty() {
                continue;
            }
            edges.extend(tools.iter().map(|t| t.r#ref.clone()));
            let handed_down = Arc::clone(self)
                .collect_transitive_deps(unrooted.clone(), credential, &tool_inputs(&tools))
                .await;
            // One source's tools must not hide what the others reach.
            edges.extend(or_what_a_cycle_names(
                credential,
                handed_down.map(|(merged, _)| {
                    let tools = merged.tools().iter().map(|t| t.r#ref.r#ref.clone());
                    let deps = merged.deps().iter().map(|d| d.r#ref.r#ref.clone());
                    tools.chain(deps).collect()
                }),
            )?);
        }
        Ok(edges)
    }
}

/// The members of `own` and of each of `below`, each once. Most nodes add
/// nothing to what one of their inputs met, and share that input's set.
fn union(own: Vec<Addr>, mut below: Vec<Arc<[Addr]>>) -> Arc<[Addr]> {
    below.sort_unstable_by_key(|set| std::cmp::Reverse(set.len()));
    let mut sets = below.into_iter();
    let largest = sets.next().unwrap_or_default();
    let mut seen: FxHashSet<&Addr> = largest.iter().collect();
    let rest: Vec<Arc<[Addr]>> = sets
        .filter(|set| !set.is_empty() && !Arc::ptr_eq(set, &largest))
        .collect();
    let added: Vec<&Addr> = own
        .iter()
        .chain(rest.iter().flat_map(|set| set.iter()))
        .filter(|c| seen.insert(c))
        .collect();
    if added.is_empty() {
        return Arc::clone(&largest);
    }
    largest.iter().chain(added).cloned().collect()
}

/// `edges`, or what is known of them when they do not resolve: the members of a
/// cycle, which all reach each other, or nothing. A source that is not used may
/// be broken, and resolving one that is used reports it. A cancellation, and a
/// probe that did not answer, fail the walk. So does a wait the memoizer's
/// debug detector refused (`HEPH_DEBUG_MEMOIZER_CYCLE=1`): it says who was
/// waiting then, nothing of `node`, and a walk that succeeds is kept.
fn or_what_a_cycle_names(
    node: &Addr,
    edges: anyhow::Result<Vec<Addr>>,
) -> anyhow::Result<Vec<Addr>> {
    edges.or_else(|e| {
        if hplugin::error::is_cancelled(&e)
            || find::<MemoizerCycleError>(&e).is_some()
            || find::<crate::engine::credential::ProbeTimedOut>(&e).is_some()
        {
            return Err(e);
        }
        not_walked(node, &e);
        Ok(find::<CycleError>(&e).map_or_else(Vec::new, |c| c.path.clone()))
    })
}

fn not_walked(node: &Addr, e: &anyhow::Error) {
    tracing::debug!(
        addr = %node, error = %format!("{e:#}"),
        "cycle check: inputs do not resolve, not walked"
    );
}

fn is_cycle(e: &anyhow::Error) -> bool {
    find::<CycleError>(e).is_some() || find::<MemoizerCycleError>(e).is_some()
}
