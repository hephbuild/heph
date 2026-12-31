//! The result of a transparent target (a group): the merged results of its
//! members. A transparent target never executes. A read of it reads each member
//! as that member's own reference selects it, so a member `:m|y` contributes
//! only its `y` group, as it does to a consumer's key.
//!
//! Every member read goes through [`Engine::result_for_unfetched`], or
//! [`Engine::result_for_no_files`] when no files are asked for. The test
//! `consumer_reads_go_through_result_for` in `tests/root` refuses a direct
//! `result_addr` here.

use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::Input;
use crate::engine::error::ShellNeedsSingleTarget;
use crate::engine::group_select::{GroupSelectionRefused, select};
use crate::engine::request_state::RequestState;
use crate::engine::result::{ExtendedTargetDef, OutputMatcher, surface_top};
use crate::engine::{EResult, Engine, ResultOptions};
use enclose::enclose;
use hmodel::htaddr::Addr;
use std::sync::Arc;

/// Whether a transparent target's inputs name exactly one distinct member addr.
///
/// It counts *executing targets*, not input entries. A group may list one member
/// twice under different output filters. Both entries resolve to the same
/// `mem_locked_result` / `mem_execute_cache` cell, keyed by addr, so only one
/// execute and one terminal wrapper ever run.
///
/// Does not allocate, because it is on the hot path. [`distinct_members`] builds
/// the list, for diagnostics only.
pub(crate) fn has_single_member<'a>(inputs: impl IntoIterator<Item = &'a Input>) -> bool {
    let mut members = inputs.into_iter().map(|input| &input.r#ref.r#ref);
    match members.next() {
        Some(first) => members.all(|member| member == first),
        None => false,
    }
}

/// The distinct member addrs of a transparent target, in declaration order.
/// For diagnostics only: it is quadratic in the member count, so the hot path
/// uses [`has_single_member`].
pub(crate) fn distinct_members<'a>(inputs: impl IntoIterator<Item = &'a Input>) -> Vec<Addr> {
    let mut out: Vec<Addr> = Vec::new();
    for input in inputs {
        if !out.contains(&input.r#ref.r#ref) {
            out.push(input.r#ref.r#ref.clone());
        }
    }
    out
}

/// How a transparent target is read: what
/// [`transparent_result`](Engine::transparent_result) is asked for.
pub(crate) struct GroupRead<'a> {
    pub(crate) outputs: &'a OutputMatcher,
    pub(crate) opts: &'a ResultOptions,
    pub(crate) is_top: bool,
    /// Whether the members' hashes are enough: their files are not fetched
    /// ([`Engine::result_for_no_files`]), in a nested group too, and the
    /// merged result has hashes and no artifacts.
    pub(crate) no_files: bool,
}

impl Engine {
    /// The result of the transparent target `addr`, whose def is `def`: the
    /// results of the members that `read.outputs` selects, merged in declaration
    /// order. [`select`] picks the members here and in expansion, so a read takes
    /// the same members that a consumer's key records.
    pub(crate) async fn transparent_result(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        def: &ExtendedTargetDef,
        read: GroupRead<'_>,
    ) -> anyhow::Result<Arc<EResult>> {
        let GroupRead {
            outputs,
            opts,
            is_top,
            no_files,
        } = read;
        let selection = match select(&def.target_def, outputs) {
            Ok(selection) => selection,
            Err(refusal) => {
                let e = GroupSelectionRefused {
                    consumer: None,
                    input: TargetAddr {
                        r#ref: addr.clone(),
                        output: Some(refusal.selector.clone()),
                        filters: Vec::new(),
                    },
                    refusal,
                }
                .into();
                let e = self.fail_unscoped(&rs, addr, e, is_top).await;
                return Err(surface_top(is_top, &rs, e));
            }
        };
        let mut opts = opts.clone();
        // `--shell=<this group>`. A transparent target never executes, so it
        // has no sandbox to enter. A bare `--shell` reaches the member through
        // the inlining, but an address matches only the group itself. Refuse
        // it here, where the members are known, so that the error can name
        // them. Otherwise the run would finish and report the addr as "not
        // part of this run".
        if rs.shell_target().is_some_and(|target| target.addr == *addr) {
            return Err(ShellNeedsSingleTarget::Group {
                addr: addr.clone(),
                members: distinct_members(&def.target_def.inputs),
            }
            .into());
        }
        // Dependencies are never interactive: the terminal goes only to the
        // single target the user named. Three places enforce this, and
        // together they guarantee at most one live terminal wrapper per
        // request, at any nesting depth:
        //
        // - Here: the members of a group of two or more are dependencies of
        //   the run, so they do not get the terminal. A group of one is only
        //   another name for its member, so `heph run //:dev` behaves like
        //   running that member.
        // - Dependency resolution. `meta` builds the deps while it computes
        //   the parent's `hashin`. It is memoized per addr and has no `opts`,
        //   so it cannot pass a wrapper on. `inputs_result_exec` then fetches
        //   them again with `ResultOptions::default()`. The test
        //   `deps_never_inherit_the_terminal` covers this.
        // - `Engine::result` clears `interactive` for any matcher that is not
        //   an `Addr`, because a selection names no single target.
        //
        // Siblings that shared the terminal would break it. Each member's
        // wrapper builds its own `TtyReader`, so the readers would race for
        // the same input, and the kernel would pick which one gets a
        // keystroke. The first member to finish would also resume the TUI
        // while its siblings still run: that enables raw mode again and stops
        // suppressing Ctrl-C. The resume also queries the cursor position,
        // and a sibling's reader could take the reply.
        if !has_single_member(selection.iter()) {
            if opts.shell {
                return Err(ShellNeedsSingleTarget::Group {
                    addr: addr.clone(),
                    members: distinct_members(selection.iter()),
                }
                .into());
            }
            // `debug!`, because this is the normal behaviour of dependencies.
            // The line only answers "why didn't I get a prompt?" under `-v`.
            let dropped_terminal = opts.interactive.take().is_some();
            if dropped_terminal {
                tracing::debug!(
                    addr = %addr.format(),
                    members = selection.len(),
                    reason = "group_multi_member",
                    "group members are dependencies of the run; the terminal is not \
                     forwarded to them",
                );
            }
        }

        // Each selected member is read by its own reference. A pass-through is
        // read by its rewritten reference, `:d|x`.
        let futures: Vec<_> = selection
            .iter()
            .map(|member| {
                let member = member.r#ref.clone();
                enclose!((self => engine, rs, opts) async move {
                    // Group inlining recurses without a task hop, because it
                    // has nothing to memoize. A deep chain of groups
                    // therefore nests one boxed poll frame per level, and
                    // the stack has to grow. This is tested by
                    // `deep_transparent_group_chain_completes_on_a_2mib_stack`.
                    let result = match no_files {
                        true => engine.result_for_no_files(rs, &member, &opts),
                        // The merged result's reader fetches.
                        false => engine.result_for_unfetched(rs, &member, &opts),
                    };
                    crate::engine::grow_stack::grow_stack(result).await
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
        // No key reads this result: expansion keys each member on its own
        // record. Only a read of the merged result pays for this allocation.
        merged.artifacts_meta = meta.into();
        Ok(Arc::new(merged))
    }
}
