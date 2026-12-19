//! The result of a transparent target (a group): its members' results,
//! merged. A transparent target never executes; reading it reads each member
//! as that member's own reference selects it (D2), so a member `:m|y`
//! contributes its `y` group alone, as it does to a consumer's key.
//!
//! Every member read goes through [`Engine::result_for`]; `tests/root`'s
//! `consumer_reads_go_through_result_for` gate refuses a direct
//! `result_addr` here (D9).

use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{Input, TargetDef};
use crate::engine::error::ShellNeedsSingleTarget;
use crate::engine::request_state::RequestState;
use crate::engine::result::{ExtendedTargetDef, surface_top};
use crate::engine::{EResult, Engine, ResultOptions};
use enclose::enclose;
use hmodel::htaddr::Addr;
use std::sync::Arc;

/// The members a read of a transparent target resolves, each by its own
/// reference: the one place the merge iterates them.
fn members(def: &TargetDef) -> impl Iterator<Item = &TargetAddr> {
    def.inputs.iter().map(|input| &input.r#ref)
}

/// Whether a transparent target's inputs name exactly one distinct member addr.
///
/// The unit is the *executing target*, not the input entry: a group may list one
/// member twice under different output filters, and both entries resolve to the
/// same addr-keyed `mem_locked_result` / `mem_execute_cache` cell, so only one
/// execute — and therefore only one terminal wrapper — ever runs. Allocation-free
/// on the hot path; the deduplicated list is materialized only for diagnostics.
pub(crate) fn has_single_member(inputs: &[Input]) -> bool {
    let mut members = inputs.iter().map(|input| &input.r#ref.r#ref);
    match members.next() {
        Some(first) => members.all(|member| member == first),
        None => false,
    }
}

/// The distinct member addrs of a transparent target, in declaration order.
/// Diagnostics only — quadratic in the member count, which is why the hot-path
/// check is [`has_single_member`].
pub(crate) fn distinct_members(inputs: &[Input]) -> Vec<Addr> {
    let mut out: Vec<Addr> = Vec::with_capacity(inputs.len());
    for input in inputs {
        if !out.contains(&input.r#ref.r#ref) {
            out.push(input.r#ref.r#ref.clone());
        }
    }
    out
}

impl Engine {
    /// The result of the transparent target `addr`, whose def is `def`: its
    /// members' results, merged in declaration order.
    pub(crate) async fn transparent_result(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        def: &ExtendedTargetDef,
        opts: &ResultOptions,
        is_top: bool,
    ) -> anyhow::Result<Arc<EResult>> {
        let mut opts = opts.clone();
        // `--shell=<this group>`. A transparent target never executes, so it
        // has no sandbox to enter — and unlike bare `--shell`, which reaches
        // the member by simply riding the inlining, an address matches one
        // addr and this is not one that can ever run. Refuse it here, where
        // the members are in hand, rather than letting the run finish and
        // report the addr as "not part of this run": naming them is what
        // makes the message actionable.
        if rs.shell_target().is_some_and(|target| target.addr == *addr) {
            return Err(ShellNeedsSingleTarget::Group {
                addr: addr.clone(),
                members: distinct_members(&def.target_def.inputs),
            }
            .into());
        }
        // Dependencies are never interactive. The terminal goes to the
        // single target the user named — never to something the engine
        // pulled in on its behalf.
        //
        // A transparent group with two or more members is exactly that
        // case: inlining is an implementation detail, and what the members
        // *are* is the run's dependencies. So this gate and the
        // `ResultOptions::default()` that dependency resolution already uses
        // are one principle enforced at two points, not two rules that
        // happen to agree — which is why `deps_never_inherit_the_terminal`
        // guards the general form of what this line is an instance of.
        // (Dependency resolution is doubly safe: deps are built by `meta`
        // while computing the parent's `hashin`, and `meta` is memoized per
        // addr with no `opts` in scope at all, so it *cannot* propagate a
        // wrapper; `inputs_result_exec` then re-fetches them with
        // `ResultOptions::default()`.)
        //
        // A group of one is a *name*, not a fan-out — there is nothing to
        // call a dependency — so inlining hands the terminal straight
        // through and `heph run //:dev` behaves like running its one member.
        //
        // The third enforcement point is `Engine::result`, which clears
        // `interactive` for any non-`Addr` matcher: a selection names no
        // single target to give the terminal to. Together the three
        // guarantee at most one live terminal wrapper per request, at any
        // nesting depth.
        //
        // Sharing the terminal between siblings is not merely untidy: each
        // member's wrapper builds its own `TtyReader`, so several readers
        // race the same terminal input queue and a keystroke lands in
        // whichever one the kernel picks; and the first member to finish
        // resumes the TUI (re-enabling raw mode and clearing Ctrl-C
        // suppression) underneath its live siblings — including the
        // cursor-position query the resume re-anchor issues, whose reply a
        // sibling's reader can swallow.
        if !has_single_member(&def.target_def.inputs) {
            if opts.shell {
                return Err(ShellNeedsSingleTarget::Group {
                    addr: addr.clone(),
                    members: distinct_members(&def.target_def.inputs),
                }
                .into());
            }
            // `debug!`, not `info!` or a warning: nothing surprising
            // happened. Dependencies have never been interactive, and these
            // members are dependencies — there is no expectation to correct,
            // only a "why didn't I get a prompt?" to answer under `-v`.
            let dropped_terminal = opts.interactive.take().is_some();
            if dropped_terminal {
                tracing::debug!(
                    addr = %addr.format(),
                    members = def.target_def.inputs.len(),
                    reason = "group_multi_member",
                    "group members are dependencies of the run; the terminal is not \
                     forwarded to them",
                );
            }
        }

        let futures: Vec<_> = members(&def.target_def)
            .map(|member| {
                let member = member.clone();
                enclose!((self => engine, rs, opts) async move {
                    // The one surviving GrowStack site: group inlining
                    // recurses without a task hop (deliberately — nothing
                    // to memoize), so a deep group chain nests one boxed
                    // poll frame per level. See the pinned 2 MiB
                    // deep_transparent_group test.
                    crate::engine::grow_stack::grow_stack(
                        engine.result_for(rs, &member, &opts),
                    )
                    .await
                })
            })
            .collect();
        let results = match crate::engine::fanout::join_all_failable(futures, rs.fail_fast()).await
        {
            Ok(results) => results,
            Err(e) => {
                let e = self.fail_unscoped(&rs, addr, e, is_top).await;
                return Err(surface_top(is_top, &rs, e));
            }
        };
        let mut merged = EResult::default();
        let mut meta = Vec::new();
        for r in &results {
            merged.artifacts.extend(r.artifacts.iter().cloned());
            merged
                .support_artifacts
                .extend(r.support_artifacts.iter().cloned());
            meta.extend(r.artifacts_meta.iter().cloned());
        }
        // No key reads this result (D12): expansion keys each member on
        // its own record, so this one allocation is the merge's alone.
        merged.artifacts_meta = meta.into();
        Ok(Arc::new(merged))
    }
}
