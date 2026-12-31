//! What a target with `cache.key_on = "inputs"` may not have: a value its run
//! reads and no `hashin` holds. Its dependents are keyed on its `hashin`, so
//! such a value could change its output without changing their keys.
//!
//! The engine asks this of every driver's final def. What only the driver can
//! see (exec's own `runtime_env` and `runtime_pass_env`) the driver refuses.

use crate::engine::deferred::{DeferredRef, Producer, RUNTIME_READ};
use crate::engine::expand::{MergedTransitives, TransitiveOption, keyed_on_hashin};
use hcore::references::ReferenceKind;
use hmodel::htaddr::Addr;
use hplugin::driver::sandbox::{EnvValue, Sandbox};
use hplugin::driver::targetdef::{InputOrigin, TargetDef};

/// Refuses `"inputs"` on `def`, the final one, where it cannot hold: `merged`
/// is what its deps' `transitive`s add, `declared` who declared each entry of
/// it, and `refs` the deferred references of its config. The caller names the
/// target.
pub(crate) fn check(
    def: &TargetDef,
    merged: Option<&Sandbox>,
    declared: &MergedTransitives,
    refs: &[DeferredRef],
) -> anyhow::Result<()> {
    if !keyed_on_hashin(def) {
        return Ok(());
    }
    def.check_dependents_key()?;
    let found = merged
        .and_then(|sb| unhashed_transitive(sb, declared))
        .or_else(|| runtime_read(refs))
        .or_else(|| unhashed_input(def));
    let Some(Unhashed { what, instead }) = found else {
        return Ok(());
    };
    anyhow::bail!(
        "`cache.key_on = \"inputs\"` cannot go with {what}: the run can read it, no cache key \
         holds it, and dependents would keep results built from an old value. {instead}, or set \
         `\"key_on\": \"output\"` in `cache`"
    )
}

/// One value a run can read and no `hashin` holds.
struct Unhashed {
    /// The value and where it was declared.
    what: String,
    /// What to write in its place, as the start of a sentence.
    instead: String,
}

/// The first unhashed entry of `sb`, what a target's deps hand down.
fn unhashed_transitive(sb: &Sandbox, declared: &MergedTransitives) -> Option<Unhashed> {
    let from = |by: Option<&Addr>| match by {
        Some(by) => format!("from the `transitive` of {by}"),
        None => "from a dep's `transitive`".to_owned(),
    };
    // By name: a map's order would change the message from run to run.
    let env = sb.env.iter().filter(|(_, e)| !e.hash).min_by_key(|e| e.0);
    if let Some((name, env)) = env {
        let from = from(declared.env_declarer(name));
        return Some(match env.value {
            EnvValue::Pass => Unhashed {
                what: format!("the `runtime_pass_env` variable `{name}` {from}"),
                instead: format!("List `{name}` in `pass_env` there"),
            },
            EnvValue::Literal(_) => Unhashed {
                what: format!("the unhashed variable `{name}` {from}"),
                instead: format!("Set `{name}` in `env` there"),
            },
        });
    }
    if let Some(tool) = sb.tools().iter().find(|t| !t.hash) {
        let from = from(declared.declarer(TransitiveOption::Tools, &tool.r#ref));
        return Some(Unhashed {
            what: format!("the unhashed tool {} {from}", tool.r#ref),
            instead: "List it in `tools` there".to_owned(),
        });
    }
    // A dep that is not a runtime one is never staged.
    let dep = sb.deps().iter().find(|d| d.runtime && !d.hash)?;
    let from = from(declared.declarer(TransitiveOption::Deps, &dep.r#ref));
    Some(Unhashed {
        what: format!("the unhashed runtime dep {} {from}", dep.r#ref),
        instead: "List it in `deps` there".to_owned(),
    })
}

/// The first `${runtime_read://…}` of a config.
fn runtime_read(refs: &[DeferredRef]) -> Option<Unhashed> {
    refs.iter().find_map(|r| {
        let runtime = |p: &&Producer| p.kind == ReferenceKind::RuntimeRead;
        let p = r.producers.iter().find(runtime)?;
        Some(Unhashed {
            what: format!("`${{{RUNTIME_READ}:{}}}` in `{}`", p.addr, r.path),
            instead: "Use `${read://…}`".to_owned(),
        })
    })
}

/// The first unhashed input of `def` that is staged for its run.
///
/// The driver's own inputs ([`InputOrigin::Driver`]) are accepted, for example
/// the nix a pinned `nix` target is built with. Nobody declared such an input,
/// so there is nothing to change, and by leaving it unhashed the driver states
/// that the output does not depend on it. An input whose driver does not state
/// an origin is refused, so that a driver has to state it.
fn unhashed_input(def: &TargetDef) -> Option<Unhashed> {
    let input = def
        .inputs
        .iter()
        .find(|i| i.runtime && !i.hashed && i.origin != InputOrigin::Driver)?;
    let option = input
        .origin
        .label()
        .map(|option| format!(", from `{option}`"))
        .unwrap_or_default();
    Some(Unhashed {
        what: format!("the unhashed input {}{option}", input.r#ref),
        instead: "Make it a hashed dep".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::TargetAddr;
    use hplugin::driver::sandbox::{Dep, Env, Mode, Tool};
    use hplugin::driver::targetdef::{CacheConfig, DependentsKey, Input, InputMode};

    fn target(addr: &str) -> TargetAddr {
        TargetAddr::from(parse_addr(addr).expect("addr"))
    }

    fn env(value: EnvValue, hash: bool) -> Env {
        Env {
            value,
            hash,
            append: false,
            append_prefix: String::new(),
        }
    }

    fn tool(hash: bool) -> Tool {
        Tool {
            r#ref: target("//t:tool"),
            hash,
            id: "tool||0".to_owned(),
            ..Default::default()
        }
    }

    fn dep(runtime: bool, hash: bool) -> Dep {
        Dep {
            r#ref: target("//t:dep"),
            mode: Mode::None,
            runtime,
            hash,
            id: "dep||0".to_owned(),
            ..Default::default()
        }
    }

    fn def(inputs: Vec<Input>) -> TargetDef {
        let mut def = TargetDef {
            inputs,
            cache: CacheConfig::on(false),
            ..Default::default()
        };
        def.cache.dependents_key = DependentsKey::Hashin;
        def
    }

    /// Covers every list a `transitive` can hold, reached through a group. An
    /// unhashed entry is refused, and the error names the entry and the member
    /// that declares it. A hashed entry is accepted, and so is an unhashed one
    /// in the default mode.
    #[test]
    fn an_unhashed_transitive_value_is_refused() {
        type Fill = fn(&mut Sandbox, bool);
        let rows: [(&str, &str, Fill); 4] = [
            (
                "the `runtime_pass_env` variable `K`",
                "`pass_env`",
                |s, h| {
                    s.env.insert("K".to_owned(), env(EnvValue::Pass, h));
                },
            ),
            ("the unhashed variable `K`", "`env`", |s, h| {
                let value = EnvValue::Literal("v".to_owned());
                s.env.insert("K".to_owned(), env(value, h));
            }),
            ("the unhashed tool //t:tool", "`tools`", |s, h| {
                s.push_tool(tool(h));
            }),
            ("the unhashed runtime dep //t:dep", "`deps`", |s, h| {
                s.push_dep(dep(true, h));
            }),
        ];
        for (what, instead, fill) in rows {
            let check = |hash: bool, def: &TargetDef| {
                let mut declared = Sandbox::default();
                fill(&mut declared, hash);
                let (mut group_sb, mut group) = (Sandbox::default(), MergedTransitives::default());
                let member = parse_addr("//p:member").expect("addr");
                group.merge(&mut group_sb, declared, "_g", &member, None);
                let (mut sb, mut merged) = (Sandbox::default(), MergedTransitives::default());
                let via = parse_addr("//p:group").expect("addr");
                merged.merge(&mut sb, group_sb, "_c", &via, Some(&group));
                super::check(def, Some(&sb), &merged, &[])
            };
            check(true, &def(vec![])).expect(what);
            let err = check(false, &def(vec![])).expect_err(what).to_string();
            let want = format!("cannot go with {what} from the `transitive` of //p:member:");
            assert!(err.contains(&want), "want {want}\ngot {err}");
            assert!(err.contains(&format!("in {instead} there")), "{err}");

            let mut off = def(vec![]);
            off.cache.dependents_key = DependentsKey::Hashout;
            check(false, &off).expect(what);
        }
    }

    /// A hash-only dep a `transitive` adds is never staged.
    #[test]
    fn an_unstaged_transitive_dep_is_accepted() {
        let mut sb = Sandbox::default();
        sb.push_dep(dep(false, false));
        check(&def(vec![]), Some(&sb), &MergedTransitives::default(), &[]).expect("accepted");
    }

    /// A target's own unhashed input is refused whoever declared it, and also
    /// when its driver does not state the origin. Only one that the driver
    /// states is its own is accepted. One that is not staged (a scratch, a
    /// credential) is not checked.
    #[test]
    fn only_a_drivers_own_unhashed_input_is_accepted() {
        let input = |origin, hashed, runtime| Input {
            r#ref: target("//t:in"),
            mode: InputMode::Standard,
            origin_id: "in".to_owned(),
            annotations: Default::default(),
            hashed,
            runtime,
            origin,
            dep_name: String::new(),
        };
        use InputOrigin as O;
        for (input, refused) in [
            (input(O::Driver, false, true), None),
            (input(O::RuntimeDeps, true, true), None),
            (input(O::Credentials, false, false), None),
            (input(O::Unspecified, false, true), Some("//t:in:")),
            (
                input(O::RuntimeDeps, false, true),
                Some("//t:in, from `runtime_deps`:"),
            ),
        ] {
            let case = format!("{:?}", input.origin);
            let got = check(&def(vec![input]), None, &MergedTransitives::default(), &[]);
            match (got, refused) {
                (Ok(()), None) => {}
                (Err(e), Some(want)) => assert!(e.to_string().contains(want), "{case}: {e}"),
                (got, _) => panic!("{case}: {got:?}"),
            }
        }
    }
}
