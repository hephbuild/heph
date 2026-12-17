use std::sync::Arc;

use anyhow::Context as _;
use enclose::enclose;
use futures::{Stream, TryStreamExt};
use hcore::hmemoizer::downcast_chain_ref;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;

use crate::engine::Engine;
use crate::engine::credential_reach::{self, ReachKind};
use crate::engine::discovery::{Discovery, GapScope, Gaps, Stage, is_cancellation, provider_of};
use crate::engine::error::CycleError;
use crate::engine::query::skip_unresolvable;
use crate::engine::request_state::RequestState;

/// A target that uses the one revdeps was asked about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependent {
    pub addr: Addr,
    /// Empty when the dependent declares the target as a direct input. A
    /// credential declares none: set, it is how the credential's sources
    /// reach the target, each `(source, kind)` once, in chain order.
    pub via: Vec<(usize, ReachKind)>,
}

impl Engine {
    /// Stream every target in `scope` that declares `target` as a direct
    /// dependency — the reverse of `get_direct_def`'s inputs. This answers
    /// "which targets reference this one", the precise inverse of the build
    /// graph edge.
    ///
    /// A credential is a dependent too when one of its sources reaches
    /// `target` ([`credential_reach::reached`]): read from its declaration,
    /// like the explorer's expansion, never from a graph edge, so nothing
    /// about it reaches the build graph or a hash.
    ///
    /// Candidates are consumed straight off the query stream and resolved
    /// concurrently (bounded by `concurrency`); dependents are yielded as they
    /// are found, so nothing is ever materialized in bulk — the whole graph can
    /// be many thousands of addrs. Output order follows completion order, not a
    /// stable sort; a caller that needs determinism sorts the collected result.
    pub fn revdeps<'a>(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        target: Addr,
        scope: &'a Matcher,
        discovery: Discovery,
    ) -> impl Stream<Item = anyhow::Result<Dependent>> + 'a {
        // Cap in-flight def resolutions; the engine's own semaphores gate the
        // real work, this just bounds the orchestration set held off the stream.
        let concurrency = crate::engine::fanout::discovery_concurrency();
        // The walk itself rarely resolves anything for a package scope; the
        // candidate's def is resolved here, so this is where most of a revdeps
        // run's skips happen.
        let gaps = discovery.gaps().cloned();

        Arc::clone(&self)
            .query(rs.clone(), scope, discovery)
            .map_err(|e| e.context("listing candidate targets"))
            .map_ok(move |candidate| {
                enclose!((self => engine, rs, target, gaps) async move {
                    resolve_dependent(&engine, &rs, candidate, &target, gaps.as_deref()).await
                })
            })
            .try_buffer_unordered(concurrency)
            // Drop the non-dependents (`None`); real errors still propagate.
            .try_filter_map(|dependent| async move { Ok(dependent) })
    }
}

/// Resolve one candidate: is `target` among its direct inputs? Returns the
/// candidate's addr when it is, `None` when it isn't or when the candidate can't
/// be resolved standalone — or, with `gaps`, when it could not be resolved at
/// all, which is then recorded rather than failing the whole run.
async fn resolve_dependent(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    candidate: Addr,
    target: &Addr,
    gaps: Option<&Gaps>,
) -> anyhow::Result<Option<Dependent>> {
    let res = Arc::clone(engine)
        .get_direct_def(rs.clone(), &candidate)
        .await;
    // On top of the candidate that is not a target at all (`skip_unresolvable`):
    // a candidate that cycles back to the query target cannot be a resolvable
    // dependent either. Skip it the way the query resolver does.
    let res = match res {
        Err(e) if downcast_chain_ref::<CycleError>(&e).is_some() => return Ok(None),
        res => res,
    };
    let def = match (skip_unresolvable(&candidate, res), gaps) {
        (Ok(Some(def)), _) => def,
        (Ok(None), _) => return Ok(None),
        (Err(e), Some(gaps)) if !is_cancellation(rs, &e) => {
            let provider = provider_of(&e).to_owned();
            gaps.record(rs, Stage::Def, &provider, GapScope::Target(candidate), e);
            return Ok(None);
        }
        (Err(e), _) => return Err(e),
    };
    let uses = def
        .target_def
        .inputs
        .iter()
        .any(|input| input.r#ref.r#ref == *target);
    if uses {
        return Ok(Some(Dependent {
            addr: candidate,
            via: Vec::new(),
        }));
    }
    // A credential's def has no inputs; its sources say what it reaches.
    // The spec is memoized: the def above resolved it.
    let spec = Arc::clone(engine)
        .get_spec(rs.clone(), &candidate)
        .await
        .with_context(|| format!("resolving {}", candidate.format()))?;
    if !credential_reach::is_credential_spec(&spec.spec) {
        return Ok(None);
    }
    let via: Vec<_> = credential_reach::reached(engine, rs, &candidate, &spec.spec)
        .await
        .with_context(|| format!("reading the sources of credential {}", candidate.format()))?
        .into_iter()
        .filter(|r| r.r#ref.r#ref == *target)
        .map(|r| (r.source, r.kind))
        .collect();
    Ok((!via.is_empty()).then_some(Dependent {
        addr: candidate,
        via,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use hbuiltins::pluginstatictarget;
    use hmodel::htaddr::parse_addr;
    use hmodel::htpkg::PkgBuf;
    use std::collections::HashMap;

    /// A static `exec` target depending on `deps` (default group) — addr strings.
    fn target(addr: &str, deps: &[&str]) -> pluginstatictarget::Target {
        let mut dep_map = HashMap::new();
        if !deps.is_empty() {
            dep_map.insert(
                String::new(),
                deps.iter().map(|d| (*d).to_string()).collect(),
            );
        }
        pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some("true".to_string()),
            deps: dep_map,
            ..Default::default()
        }
    }

    fn make_engine(
        targets: Vec<pluginstatictarget::Target>,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempfile::tempdir()?;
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

    fn all() -> Matcher {
        Matcher::PackagePrefix(PkgBuf::from(""))
    }

    /// Drain the revdeps stream and return the dependents' formatted addrs,
    /// sorted.
    async fn collect_sorted(
        engine: Arc<Engine>,
        rs: Arc<RequestState>,
        target: Addr,
        scope: Matcher,
    ) -> anyhow::Result<Vec<String>> {
        let dependents: Vec<Dependent> = engine
            .revdeps(rs, target, &scope, Discovery::Complete)
            .try_collect()
            .await?;
        let mut dependents: Vec<String> = dependents.iter().map(|d| d.addr.format()).collect();
        dependents.sort();
        Ok(dependents)
    }

    #[tokio::test]
    async fn finds_direct_users() -> anyhow::Result<()> {
        // //lib:core is used by //app:a and //app:b, not //other:c.
        let (engine, _root) = make_engine(vec![
            target("//lib:core", &[]),
            target("//app:a", &["//lib:core"]),
            target("//app:b", &["//lib:core"]),
            target("//other:c", &[]),
        ])?;
        let rs = engine.new_state();
        let core = parse_addr("//lib:core")?;

        let users = collect_sorted(Arc::clone(&engine), rs, core, all()).await?;
        assert_eq!(users, vec!["//app:a".to_string(), "//app:b".to_string()]);
        Ok(())
    }

    /// A credential's def has no inputs, yet it uses what its sources reach:
    /// the credential a source needs, the credential it delegates to, the
    /// producer it runs, its tools, its runner. Each is a revdeps edge to the credential,
    /// saying through which source and as what.
    #[tokio::test]
    async fn a_credential_uses_what_its_sources_reach() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let s = |v: &str| Value::String(v.to_string());
        let list = |items: &[&str]| Value::List(items.iter().map(|i| s(i)).collect());
        let map = |entries: Vec<(&str, Value)>| {
            Value::Map(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            )
        };
        let credential = |a: &str, sources: Vec<Value>| pluginstatictarget::Target {
            addr: a.to_string(),
            driver: hbuiltins::plugincredential::DRIVER_NAME.to_string(),
            raw_config: [
                ("sources".to_string(), Value::List(sources)),
                (
                    "present".to_string(),
                    map(vec![("env", map(vec![("TOKEN", s("${value}"))]))]),
                ),
            ]
            .into(),
            ..Default::default()
        };
        let (engine, _root) = make_engine(vec![
            credential(
                "//auth:kube",
                vec![
                    map(vec![
                        ("kind", s("exec")),
                        ("run", list(&["kubectl-token"])),
                        ("tools", list(&["//tools:kubectl"])),
                        ("credentials", list(&["//auth:vault"])),
                    ]),
                    s("//auth:_kube"),
                    map(vec![
                        ("kind", s("exec")),
                        ("run", list(&["kube-token"])),
                        ("runner", s("//tools:devenv")),
                    ]),
                ],
            ),
            credential(
                "//auth:vault",
                vec![map(vec![("kind", s("env")), ("names", list(&["VALUE"]))])],
            ),
            credential("//auth:gcp", vec![s("//auth:kube")]),
            target("//auth:_kube", &[]),
            target("//tools:kubectl", &[]),
            target("//tools:devenv", &[]),
            target("//app:a", &["//tools:kubectl"]),
        ])?;
        let users = |of: &str| {
            let engine = Arc::clone(&engine);
            let of = parse_addr(of).expect("addr");
            async move {
                let mut found: Vec<(String, Vec<(usize, ReachKind)>)> = Arc::clone(&engine)
                    .revdeps(engine.new_state(), of, &all(), Discovery::Complete)
                    .map_ok(|d| (d.addr.format(), d.via))
                    .try_collect()
                    .await?;
                found.sort_by(|a, b| a.0.cmp(&b.0));
                anyhow::Ok(found)
            }
        };
        let kube = || "//auth:kube".to_string();
        assert_eq!(
            users("//auth:_kube").await?,
            [(kube(), vec![(2, ReachKind::Producer)])]
        );
        assert_eq!(
            users("//auth:vault").await?,
            [(kube(), vec![(1, ReachKind::Needs)])]
        );
        assert_eq!(
            users("//tools:kubectl").await?,
            [
                ("//app:a".to_string(), vec![]),
                (kube(), vec![(1, ReachKind::Tool)]),
            ]
        );
        assert_eq!(
            users("//tools:devenv").await?,
            [(kube(), vec![(3, ReachKind::Runner)])]
        );
        assert_eq!(
            users("//auth:kube").await?,
            [("//auth:gcp".to_string(), vec![(1, ReachKind::Delegate)])]
        );
        Ok(())
    }

    #[tokio::test]
    async fn scope_restricts_search() -> anyhow::Result<()> {
        let (engine, _root) = make_engine(vec![
            target("//lib:core", &[]),
            target("//app:a", &["//lib:core"]),
            target("//tool:t", &["//lib:core"]),
        ])?;
        let rs = engine.new_state();
        let core = parse_addr("//lib:core")?;

        // Only search within //app — //tool:t must not appear.
        let scope = Matcher::PackagePrefix(PkgBuf::from("app"));
        let users = collect_sorted(Arc::clone(&engine), rs, core, scope).await?;
        assert_eq!(users, vec!["//app:a".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn no_users_is_empty() -> anyhow::Result<()> {
        let (engine, _root) = make_engine(vec![target("//lib:core", &[]), target("//app:a", &[])])?;
        let rs = engine.new_state();
        let core = parse_addr("//lib:core")?;

        let users = collect_sorted(Arc::clone(&engine), rs, core, all()).await?;
        assert!(users.is_empty());
        Ok(())
    }

    /// A package scope decides every candidate from its address, so revdeps
    /// meets an unresolvable candidate when it resolves the def, not in the
    /// walk. Kept going, that candidate is recorded and the real dependents
    /// are still found.
    #[tokio::test]
    async fn keep_going_records_a_candidate_whose_def_fails() -> anyhow::Result<()> {
        let (mut engine, _root) = make_engine(vec![
            target("//lib:core", &[]),
            target("//app:a", &["//lib:core"]),
        ])?;
        Arc::get_mut(&mut engine)
            .expect("unshared")
            .register_provider(|_| {
                Box::new(
                    crate::engine::fault_provider::FaultProvider::unresolvable(vec![
                        parse_addr("//go/broken:x").expect("addr"),
                    ])
                    .expect("fault provider"),
                )
            })?;
        let core = parse_addr("//lib:core")?;
        let scope = all();

        let gaps = Gaps::new("//...");
        let users: Vec<Dependent> = Arc::clone(&engine)
            .revdeps(
                engine.new_state(),
                core.clone(),
                &scope,
                Discovery::KeepGoing(gaps.clone()),
            )
            .try_collect()
            .await?;
        assert_eq!(
            users,
            [Dependent {
                addr: parse_addr("//app:a")?,
                via: Vec::new()
            }]
        );
        let report = gaps.report();
        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(
            report.groups[0].examples[0].scope,
            GapScope::Target(parse_addr("//go/broken:x")?)
        );

        let complete: anyhow::Result<Vec<Dependent>> = Arc::clone(&engine)
            .revdeps(engine.new_state(), core, &scope, Discovery::Complete)
            .try_collect()
            .await;
        assert!(complete.is_err(), "a complete run still fails on it");
        Ok(())
    }
}
