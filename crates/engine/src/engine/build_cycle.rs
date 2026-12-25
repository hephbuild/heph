//! Refusing a dependency cycle before a build takes its target's lock.
//!
//! A build holds its target's gateway while it builds what only its run needs
//! (`runtime_deps`, a `${runtime_read://…}` producer), so it waits for those
//! targets' gateways in turn. That ends only if the graph has no cycle. A cycle
//! of hashed edges is met while the key is computed, before any lock. One that
//! needs an unhashed edge is not: each run would meet it only once it had
//! walked all the way round, and two runs that entered it at different targets
//! would each hold what the other waits for, in two processes that cannot see
//! each other's graph.

use crate::engine::Engine;
use crate::engine::credential::is_credential_input;
use crate::engine::driver::targetdef::Input;
use crate::engine::expand::ExpandedInputs;
use crate::engine::request_state::{AddrKey, RequestState};
use anyhow::Context as _;
use futures::future::BoxFuture;
use hcore::hmemoizer::unwrap_arc_err;
use hmodel::htaddr::Addr;
use std::sync::Arc;

impl Engine {
    /// Fail with the cycle's `CycleError` if a build of `addr` could come to
    /// wait for `addr`, or for a target this request is building it for.
    /// `rs` is `addr`'s own frame.
    ///
    /// Walks what the build may resolve while it holds the lock: `addr`'s
    /// unhashed inputs, and everything below them. Its hashed inputs are
    /// settled by then, and one that has to be built again makes this check
    /// itself. Costs nothing for a target with no unhashed input.
    ///
    /// Credentials are not entered: which of its sources a credential uses is
    /// known only once it is resolved, and a cycle through one that is not used
    /// is no error. Resolving one walks its producer's whole closure before it
    /// waits for anything (`Engine::producer_closure`).
    pub(crate) async fn refuse_build_cycle(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        let inputs = Arc::clone(self)
            .expanded_inputs_for(Arc::clone(rs), addr)
            .await
            .with_context(|| format!("list the inputs of {addr}"))?;
        self.walk_inputs(rs, &inputs, |input| !input.hashed).await
    }

    /// Record the edge to each of `inputs` that `follow` keeps, which is where
    /// a cycle is refused, then walk below it.
    async fn walk_inputs(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        inputs: &ExpandedInputs,
        follow: impl Fn(&Input) -> bool,
    ) -> anyhow::Result<()> {
        let mut below = Vec::new();
        for (input, def) in inputs.with_defs() {
            if !follow(input) || is_credential_input(input) {
                continue;
            }
            let dep = &input.r#ref.r#ref;
            // Before the walk below waits on `dep`'s cell, which a cycle
            // would have wait on itself.
            rs.track_dep(dep).map_err(anyhow::Error::new)?;
            if !def.target_def.inputs.is_empty() {
                below.push(self.walk_below(rs, dep.clone()));
            }
        }
        futures::future::try_join_all(below).await?;
        Ok(())
    }

    /// Walk every edge below `node`, once per request.
    fn walk_below(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        node: Addr,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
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
                            tracing::debug!(
                                addr = %node, error = %format!("{e:#}"),
                                "cycle check: inputs do not resolve, not walked"
                            );
                            return Ok(());
                        }
                    };
                    engine.walk_inputs(&rs, &inputs, |_| true).await
                })
            })
            .await
            .map_err(unwrap_arc_err)
        })
    }
}

fn is_cycle(e: &anyhow::Error) -> bool {
    use hcore::hmemoizer::{MemoizerCycleError, find};
    find::<hplugin::error::CycleError>(e).is_some() || find::<MemoizerCycleError>(e).is_some()
}
