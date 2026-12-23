//! Realizing (H3): running every target of a hashed closure whose dependents
//! are keyed on its `hashin`, before what was keyed over it runs or hands out
//! files.
//!
//! A cached dependent is found without such a target ever having run on this
//! machine, and its files may only work where it has (a binary linked against
//! a `/nix/store` path). [`ResultMeta::realize`](crate::engine::meta::ResultMeta)
//! says which targets those are. Nothing is compared afterwards: no key here
//! holds their output.
//!
//! Never while holding the write lock of the target whose closure it is (I3).

use crate::engine::request_state::RequestState;
use crate::engine::{Engine, OutputMatcher, ResultOptions};
use hmodel::htaddr::Addr;
use std::sync::Arc;

impl RequestState {
    /// Whether some target of `set` has yet to be realized by this request.
    /// Free for an empty set, which is every set of a workspace with no
    /// `"hashin"` target.
    pub(crate) fn unrealized(&self, set: &[Addr]) -> bool {
        if set.is_empty() {
            return false;
        }
        let done = self.data.realized.lock();
        set.iter().any(|addr| !done.contains(addr))
    }
}

impl Engine {
    /// Run, or find in the local cache, every target of `set` this request has
    /// not realized yet. Each fails under its own address, so it is the one
    /// blamed. A hash-only request runs nothing: a target that is not cached
    /// is its usual `HashUnknownError`.
    ///
    /// Resolved on `rs`, whose parent is the target that needs them: they are
    /// in its hashed closure, so the edges close no cycle.
    pub(crate) async fn realize(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        set: &[Addr],
    ) -> anyhow::Result<()> {
        let todo: Vec<&Addr> = {
            let done = rs.data.realized.lock();
            set.iter().filter(|addr| !done.contains(*addr)).collect()
        };
        let opts = ResultOptions::default();
        let runs = todo.into_iter().map(|addr| {
            let (engine, rs, opts) = (Arc::clone(self), Arc::clone(rs), &opts);
            async move {
                // The one place that says why it runs: what needs it can be
                // far above it, over targets that were all cached.
                tracing::debug!(
                    addr = %addr,
                    needed_by = rs.parent().map(tracing::field::display),
                    "resolving a target that dependents were keyed on without running it, \
                     before its files are used"
                );
                engine
                    .result_addr(Arc::clone(&rs), addr, OutputMatcher::None, opts)
                    .await?;
                rs.data.realized.lock().insert(addr.clone());
                anyhow::Ok(())
            }
        });
        crate::engine::fanout::join_all_failable(runs, rs.fail_fast()).await?;
        Ok(())
    }
}
