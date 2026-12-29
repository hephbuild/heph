//! What each field of a target means on an entrypoint, for a target of any
//! driver: the one place that decides whether the field is used, refused, or
//! accepted without effect.
//!
//! Every struct is destructured without `..`, so a field added to one fails to
//! compile here until somebody decides. A driver decides the same way about its
//! own options (`TargetSpec::config`), which the engine cannot read.

use crate::engine::driver::sandbox::SandboxParts;
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::provider::{Approval, TargetMeta, TargetSpec};

/// Refuse what `spec` and `def` declare and an entrypoint would ignore without
/// a word. Nothing to check for a target that is built.
///
/// Called from `get_def_inner` on the final def, so the refusal is the same
/// for a run, `heph validate` and `heph inspect`.
pub(crate) fn validate(
    spec: &TargetSpec,
    meta: Option<&TargetMeta>,
    def: &TargetDef,
) -> anyhow::Result<()> {
    if def.entrypoint.is_none() {
        return Ok(());
    }

    let TargetSpec {
        addr,
        // Used: who parses and runs it, and with what.
        driver: _,
        config: _,
        // Used: a query selects an entrypoint by them.
        labels: _,
        transitive,
        approval,
        // Used: where a diagnostic points.
        source: _,
    } = spec;
    let refuse = |field: &str, why: &str| {
        anyhow::anyhow!(
            "`{field}` is not accepted on {addr}, an entrypoint (`entrypoint = True`): {why}"
        )
    };

    // The gate stands before a build, and an entrypoint is never built.
    let Approval {
        required,
        // Checked for a target that asks; without `required` it does nothing
        // on any target.
        notice: _,
    } = approval;
    if *required {
        return Err(refuse(
            "approval",
            "running one never asks. Drop `approval`; to be asked before each run, put it on a \
             build target with `cache = False` and add that target to the entrypoint's `deps`",
        ));
    }
    // Merged into the targets that depend on this one, and an entrypoint is
    // refused as anybody's input.
    let SandboxParts { tools, deps, env } = transitive.parts();
    if !(tools.is_empty() && deps.is_empty() && env.is_empty()) {
        return Err(refuse(
            "transitive",
            "it is for the targets that depend on this one, and nothing can depend on an \
             entrypoint. Drop `transitive`; what the entrypoint's own run needs goes in its own \
             options, such as `deps`",
        ));
    }

    if let Some(meta) = meta {
        let TargetMeta {
            // Used: shown, and turned into the ways to run it.
            doc: _,
            attach: _,
            // Used: bound into the address, and through it into the config.
            params: _,
            listed_args: _,
            // Used: an entrypoint's alone.
            endpoints: _,
        } = meta;
    }

    let TargetDef {
        // Used: `Engine::invoke` runs from these.
        addr: _,
        labels: _,
        raw_def: _,
        inputs: _,
        entrypoint: _,
        timeout: _,
        failure_outputs: _,
        // Used in part: it reserves nothing and is told the whole cpu
        // capacity, but `${resource:<pool>}` reads what it declared of every
        // other pool.
        resources: _,
        demand: _,
        // No effect, accepted: nothing is collected from an invocation.
        outputs: _,
        support_files: _,
        // No effect, accepted: forced off before this check.
        cache: _,
        // No effect, accepted: `Entrypoint::offers_pty` decides.
        pty: _,
        // No effect, accepted: only a target's consumers read it.
        transparent: _,
        // Used: the config's references were checked by it.
        strict_references: _,
        // Not a declaration: the driver's digest.
        hash: _,
    } = def;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::sandbox::{Dep, Sandbox};
    use crate::engine::driver::targetdef::{Entrypoint, Workdir};
    use hmodel::htaddr::parse_addr;

    fn check(edit: impl FnOnce(&mut TargetSpec), entrypoint: bool) -> Result<(), String> {
        let mut spec = TargetSpec {
            addr: parse_addr("//p:dev").expect("addr"),
            driver: "any".to_owned(),
            ..Default::default()
        };
        edit(&mut spec);
        let def = TargetDef {
            entrypoint: entrypoint.then(|| Entrypoint::new(false, Workdir::Caller)),
            ..Default::default()
        };
        validate(&spec, None, &def).map_err(|e| e.to_string())
    }

    fn approval(required: bool) -> impl FnOnce(&mut TargetSpec) {
        move |spec| spec.approval.required = required
    }

    fn transitive(spec: &mut TargetSpec) {
        spec.transitive.push_dep(Dep::default());
    }

    /// Decided by the def's entrypoint attribute, whichever driver set it, and
    /// only for a field that is set.
    #[test]
    fn a_field_without_effect_is_refused_with_what_to_do_instead() {
        assert_eq!(
            check(approval(true), true),
            Err(
                "`approval` is not accepted on //p:dev, an entrypoint (`entrypoint = True`): \
                 running one never asks. Drop `approval`; to be asked before each run, put it on \
                 a build target with `cache = False` and add that target to the entrypoint's \
                 `deps`"
                    .to_owned()
            )
        );
        assert_eq!(
            check(transitive, true),
            Err(
                "`transitive` is not accepted on //p:dev, an entrypoint (`entrypoint = True`): \
                 it is for the targets that depend on this one, and nothing can depend on an \
                 entrypoint. Drop `transitive`; what the entrypoint's own run needs goes in its \
                 own options, such as `deps`"
                    .to_owned()
            )
        );

        assert_eq!(check(approval(false), true), Ok(()));
        assert_eq!(check(|s| s.transitive = Sandbox::default(), true), Ok(()));
        assert_eq!(check(approval(true), false), Ok(()));
        assert_eq!(check(transitive, false), Ok(()));
    }
}
