//! Listed facts: what a provider's `list` says about each target without
//! `get`, how far the engine trusts it, and `heph validate`'s check that it is
//! true.
//!
//! The walks trust a listed **No**: a candidate whose merged facts rule it out
//! is dropped and never resolved — on selection walks and in the dep set of a
//! query target alike. A listed **Yes** is only a candidate whose existence is
//! confirmed as for any other. Nothing on the build path checks the facts —
//! that is the point of trusting them — so this is where they are held to the
//! specs and defs they describe.
//!
//! One reader goes further and trusts a listed Yes: `heph inspect labels`
//! (`LabelSource::Listed`) folds each candidate's listed labels without
//! confirming the candidate exists, so a label only an unresolvable listing
//! carries is printed. It prints, and never selects or builds; `--exact`
//! (`LabelSource::Resolved`) is the exact answer.

use crate::engine::Engine;
use crate::engine::discovery::{Discovery, GapScope, Stage, is_cancellation, provider_of};
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::params::refused_arg;
use crate::engine::provider::TargetSpec;
use crate::engine::query::{Candidate, skip_unresolvable};
use crate::engine::request_state::RequestState;
use crate::engine::result::EngineProviderExecutor;
use anyhow::Context as _;
use futures::StreamExt;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::{ListedFacts, MatchResult, Matcher};
use hmodel::htpkg::PkgBuf;
use hplugin::provider::ProviderExecutor;
use rustc_hash::FxHashSet;
use std::fmt;
use std::sync::Arc;

/// Whether a request's walks act on listed facts.
///
/// Set per request by the front end — the CLI maps `HEPH_NO_LISTED_FACTS=1` to
/// [`Ignore`](Self::Ignore) — and never read from the environment by the
/// engine. It is outside every cache key on purpose: the dep set a query target
/// gets is already in its def hash, so a key moves only when trust changed the
/// dep set, which only a lying fact can do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListedFactsTrust {
    /// A listed No drops a candidate without `get`.
    #[default]
    Trust,
    /// Every candidate a fact would have decided is resolved instead, as
    /// before listed facts existed.
    Ignore,
}

impl ListedFactsTrust {
    /// The trust a kill switch selects: `Ignore` when it is set.
    pub fn from_kill_switch(set: bool) -> Self {
        if set { Self::Ignore } else { Self::Trust }
    }

    pub fn trusts(self) -> bool {
        self == Self::Trust
    }
}

/// Whether any path in the def's outputs is codegen — what a listed
/// `has_codegen` claims. `support_files` don't count.
pub fn def_has_codegen(def: &TargetDef) -> bool {
    use crate::engine::driver::targetdef::path::CodegenMode;
    def.outputs
        .iter()
        .flat_map(|o| o.paths.iter())
        .any(|p| !matches!(p.codegen_tree, CodegenMode::None))
}

/// A listed fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListedField {
    Labels,
    Driver,
    HasCodegen,
    AttachHint,
    Family,
}

impl fmt::Display for ListedField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Labels => "labels",
            Self::Driver => "driver",
            Self::HasCodegen => "has_codegen",
            Self::AttachHint => "attach_hint",
            Self::Family => "family",
        })
    }
}

/// Every known field of `facts` that differs from what the target resolved
/// to, as `(field, listed, resolved)`. `meta` is the `get` response's
/// `meta`. `def` is `None` when it was not resolved, and then `has_codegen` is
/// not compared.
///
/// A listed `attach_hint` is a covering set, not an exact one (D22): it is
/// wrong only when it fails to cover a file the entries can match
/// ([`hattach::hint_covers`]), since a "no" from it is trusted.
pub fn listed_differences(
    facts: &ListedFacts,
    spec: &TargetSpec,
    meta: Option<&hplugin::provider::TargetMeta>,
    def: Option<&TargetDef>,
) -> Vec<(ListedField, String, String)> {
    let mut out = Vec::new();
    if let Some(listed) = facts.labels() {
        let resolved = ListedFacts::default().with_labels(spec.labels.iter().cloned());
        let resolved = resolved.labels().unwrap_or_default();
        if listed != resolved {
            out.push((
                ListedField::Labels,
                format!("[{}]", listed.join(", ")),
                format!("[{}]", resolved.join(", ")),
            ));
        }
    }
    if let Some(listed) = facts.driver()
        && listed != spec.driver
    {
        out.push((ListedField::Driver, listed.to_string(), spec.driver.clone()));
    }
    if let (Some(listed), Some(def)) = (facts.has_codegen(), def) {
        let resolved = def_has_codegen(def);
        if listed != resolved {
            out.push((
                ListedField::HasCodegen,
                listed.to_string(),
                resolved.to_string(),
            ));
        }
    }
    if let Some(listed) = facts.attach_hint() {
        let entries = meta.map_or(&[][..], |m| m.attach.as_slice());
        if !hattach::hint_covers(listed, entries) {
            out.push((
                ListedField::AttachHint,
                format!("[{}]", listed.join(", ")),
                format!("[{}]", hattach::attach_hint(entries).join(", ")),
            ));
        }
    }
    if let Some(listed) = facts.family() {
        let resolved = meta.is_some_and(hplugin::provider::TargetMeta::is_family);
        if listed != resolved {
            out.push((
                ListedField::Family,
                listed.to_string(),
                resolved.to_string(),
            ));
        }
    }
    out
}

/// How to stop acting on listed facts, for every message that reports one
/// wrong: the run's shrug-path warning and `heph validate`.
pub const KILL_SWITCH_HINT: &str =
    "set HEPH_NO_LISTED_FACTS=1 to resolve every target instead of trusting listed facts";

/// What `heph validate` found wrong with a provider's listing.
#[derive(Debug, Clone)]
pub enum ListedFactMismatch {
    /// A known field differs from the resolved spec (or def).
    Field {
        addr: Addr,
        /// The provider whose `list` made the claim, and whose `get` resolved it.
        provider: String,
        field: ListedField,
        listed: String,
        resolved: String,
    },
    /// A listing with a known field, for an addr another provider resolves.
    /// Every provider that lists the addr's name describes the addr (by its
    /// listing of that exact addr, else by all of its listings of the name),
    /// so this one's facts decide alongside the resolver's — or alone, if the
    /// resolver does not list the name.
    NotResolver {
        addr: Addr,
        provider: String,
        resolved_by: String,
    },
    /// A listing whose target refuses its args: the target that answers the
    /// name takes no `arg` (typically another provider's target of the same
    /// name, which declares no such param). Selections skip it as one nobody
    /// answers (`skip_unresolvable`); named outright, it fails.
    ArgsRefused {
        addr: Addr,
        /// The provider whose `list` made the claim.
        provider: String,
        /// The provider whose `get` answered the addr, and whose target
        /// refused `arg`: `provider` itself, or another one asked first.
        answered_by: String,
        arg: String,
    },
}

impl ListedFactMismatch {
    pub fn addr(&self) -> &Addr {
        match self {
            Self::Field { addr, .. }
            | Self::NotResolver { addr, .. }
            | Self::ArgsRefused { addr, .. } => addr,
        }
    }
}

impl fmt::Display for ListedFactMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field {
                addr,
                provider,
                field,
                listed,
                resolved,
            } => write!(
                f,
                "provider `{provider}` lists {} with {field} {listed}, but it resolves to {field} \
                 {resolved}. Provider `{provider}` must list exactly what its `get` returns, or \
                 leave the field unknown; {KILL_SWITCH_HINT}",
                addr.format(),
            ),
            Self::NotResolver {
                addr,
                provider,
                resolved_by,
            } => write!(
                f,
                "provider `{provider}` lists {} with listed facts, but provider `{resolved_by}` \
                 resolves it. Every lister of a name describes its targets, so `{provider}`'s \
                 facts decide for `{resolved_by}`'s target: list it with no facts, or with \
                 facts equal to what `{resolved_by}` resolves; {KILL_SWITCH_HINT}",
                addr.format(),
            ),
            // No `KILL_SWITCH_HINT`: the switch stops the walks trusting
            // listed facts, but a listing whose target refuses its args is
            // skipped on its `get` (`skip_unresolvable`) whether or not
            // facts are trusted, so it would change nothing here.
            Self::ArgsRefused {
                addr,
                provider,
                answered_by,
                arg,
            } if answered_by == provider => write!(
                f,
                "provider `{provider}` lists {}, but its own target takes no arg `{arg}`, so no \
                 selection reaches it. Provider `{provider}` must not list it, or its target \
                 must declare `{arg}` as a param",
                addr.format(),
            ),
            Self::ArgsRefused {
                addr,
                provider,
                answered_by,
                arg,
            } => write!(
                f,
                "provider `{provider}` lists {}, but provider `{answered_by}` answers it first, \
                 and its target takes no arg `{arg}`, so no selection reaches it. Rename \
                 `{answered_by}`'s target or declare `{arg}` as its param, or provider \
                 `{provider}` must not list it",
                addr.format(),
            ),
        }
    }
}

impl std::error::Error for ListedFactMismatch {}

impl Engine {
    /// Every listing in scope of `m` whose known facts differ from what its
    /// target resolves to, every listing with a known fact for an addr
    /// another provider resolves, and every listing whose target refuses its
    /// args, with facts or without.
    ///
    /// Lists each package `m` can reach and resolves every listed entry — on
    /// its own, never trusting a listed fact; one `get` per listing, memoized
    /// across providers listing the same addr. An entry no provider resolves
    /// is a candidate that is not there, and has nothing to get wrong. One
    /// whose target refuses its args is skipped by selections the same way,
    /// but a provider listed it, so it is reported
    /// ([`ListedFactMismatch::ArgsRefused`]) whether or not the listing
    /// carries facts: nothing else would say it. A listing without facts is
    /// checked for that alone. Under [`Discovery::KeepGoing`] a package or
    /// candidate that cannot be read is recorded and skipped, like the other
    /// checks' walks.
    pub async fn listed_fact_mismatches(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &Matcher,
        discovery: Discovery,
    ) -> anyhow::Result<Vec<ListedFactMismatch>> {
        let gaps = discovery.gaps().cloned();
        let pkgs = self.packages(m, &rs).await?;
        // One `list` callback surface for the whole walk, as `query` builds
        // it: stateless apart from the engine handle and the request.
        let executor: Arc<dyn ProviderExecutor> = Arc::new(EngineProviderExecutor::for_list(
            Arc::downgrade(&self),
            Arc::clone(&rs),
        ));
        let per_pkg = futures::stream::iter(pkgs)
            .map(|pkg| {
                let engine = Arc::clone(&self);
                let rs = Arc::clone(&rs);
                let executor = Arc::clone(&executor);
                let gaps = gaps.clone();
                async move {
                    let pkg = PkgBuf::from(pkg);
                    Arc::clone(&engine)
                        .package_mismatches(&rs, &executor, m, &pkg, gaps.as_deref())
                        .await
                }
            })
            .buffered(crate::engine::fanout::discovery_concurrency());
        futures::pin_mut!(per_pkg);

        let mut out = Vec::new();
        while let Some(found) = per_pkg.next().await {
            out.extend(found?);
        }
        Ok(out)
    }

    async fn package_mismatches(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        executor: &Arc<dyn ProviderExecutor>,
        m: &Matcher,
        pkg: &PkgBuf,
        gaps: Option<&crate::engine::discovery::Gaps>,
    ) -> anyhow::Result<Vec<ListedFactMismatch>> {
        // Keep-going with a sink, as the walks scan: a failed probe is the
        // probe skip they record and a failed `list` the listing skip, each
        // under the provider that failed, so the one sink counts it once
        // (EVAL-11). The other providers' listings are still checked.
        let mut scan = Arc::clone(&self)
            .scan_package(rs, executor, pkg.clone(), gaps.is_some())
            .await?;
        if let Some(gaps) = gaps {
            scan.record_skips(rs, gaps);
        }

        // Each provider's own claims, one per distinct (provider, addr,
        // facts): a provider listing an addr twice the same way is one claim,
        // twice differently is two. A listing with no facts is checked too,
        // only for the refusal of its args.
        let mut seen = FxHashSet::default();
        let listings: Vec<&Candidate> = scan
            .candidates
            .iter()
            .filter(|c| {
                m.matches_addr(&c.addr) != MatchResult::MatchNo
                    && seen.insert((c.lister, &c.addr, &c.facts))
            })
            .collect();

        let mut out = Vec::new();
        for Candidate {
            addr,
            facts,
            lister,
        } in listings
        {
            let provider = self
                .providers
                .get(*lister)
                .context("a candidate's lister is a provider index")?
                .name
                .as_str();
            let res = Arc::clone(&self).get_spec(Arc::clone(rs), addr).await;
            // Skipped by every selection, so said here: nothing else would.
            if let Err(e) = &res
                && let Some((arg, answered_by)) = refused_arg(addr, e)
            {
                out.push(ListedFactMismatch::ArgsRefused {
                    addr: addr.clone(),
                    provider: provider.to_string(),
                    answered_by: answered_by.to_owned(),
                    arg: arg.to_owned(),
                });
                continue;
            }
            // No fact to compare: the refusal was all there was to check, and
            // any other failure is its build's to report, as for any target.
            // A cancellation is not a failure of this target: it ends the
            // check as on the fact path below, so an interrupted validate
            // never reports a partial walk as complete.
            if facts.is_unknown() {
                match res {
                    Err(e) if is_cancellation(rs, &e) => return Err(e),
                    _ => continue,
                }
            }
            let spec = match skip_unresolvable(addr, res) {
                Ok(Some(spec)) => spec,
                Ok(None) => continue,
                Err(e) => match gaps {
                    Some(gaps) if !is_cancellation(rs, &e) => {
                        let provider = provider_of(&e).to_owned();
                        gaps.record(
                            rs,
                            Stage::Spec,
                            &provider,
                            GapScope::Target(addr.clone()),
                            e,
                        );
                        continue;
                    }
                    _ => return Err(e),
                },
            };
            if spec.provider != provider {
                out.push(ListedFactMismatch::NotResolver {
                    addr: addr.clone(),
                    provider: provider.to_string(),
                    resolved_by: spec.provider.clone(),
                });
                continue;
            }
            // A family has no def (I2): `get_def` refuses it, so its listed
            // `has_codegen` goes unchecked, like any other unresolved def.
            let family = spec
                .meta
                .as_deref()
                .is_some_and(hplugin::provider::TargetMeta::is_family);
            let def = if facts.has_codegen().is_some() && !family {
                match skip_unresolvable(addr, Arc::clone(&self).get_def(Arc::clone(rs), addr).await)
                {
                    Ok(def) => def,
                    Err(e) => match gaps {
                        Some(gaps) if !is_cancellation(rs, &e) => {
                            gaps.record(
                                rs,
                                Stage::Def,
                                &spec.provider,
                                GapScope::Target(addr.clone()),
                                e,
                            );
                            None
                        }
                        _ => return Err(e),
                    },
                }
            } else {
                None
            };
            let def = def.as_ref().map(|d| d.target_def.as_ref());
            for (field, listed, resolved) in
                listed_differences(facts, &spec, spec.meta.as_deref(), def)
            {
                out.push(ListedFactMismatch::Field {
                    addr: addr.clone(),
                    provider: provider.to_string(),
                    field,
                    listed,
                    resolved,
                });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::targetdef::Output;
    use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};
    use crate::engine::matcher_spec::match_spec;
    use crate::engine::matcher_target::match_target;
    use hmodel::htpkg::PkgBuf;
    use hplugin::provider::{AttachDecl, MetaDecl, TargetMeta};

    /// The whole message `heph validate` prints for a lying field, pinned:
    /// it is what a user reads to find the provider and the way out.
    #[test]
    fn field_mismatch_display() {
        let m = ListedFactMismatch::Field {
            addr: Addr::new(PkgBuf::from("p"), "t".to_string(), Default::default()),
            provider: "go".to_string(),
            field: ListedField::Driver,
            listed: "exec".to_string(),
            resolved: "bash".to_string(),
        };
        assert_eq!(
            m.to_string(),
            "provider `go` lists //p:t with driver exec, but it resolves to driver bash. \
             Provider `go` must list exactly what its `get` returns, or leave the field \
             unknown; set HEPH_NO_LISTED_FACTS=1 to resolve every target instead of trusting \
             listed facts"
        );
    }

    /// What `heph validate` prints for a listing selections skip because its
    /// target refuses its args, pinned: it names the arg, the provider whose
    /// target answers it, and the ways out — for another provider's target,
    /// and for the lister's own.
    #[test]
    fn args_refused_display() {
        let refused = |answered_by: &str| ListedFactMismatch::ArgsRefused {
            addr: hmodel::htaddr::parse_addr("//lib:build@v=host").expect("addr"),
            provider: "go".to_string(),
            answered_by: answered_by.to_string(),
            arg: "v".to_string(),
        };
        assert_eq!(
            refused("buildfile").to_string(),
            "provider `go` lists //lib:build@v=host, but provider `buildfile` answers it first, \
             and its target takes no arg `v`, so no selection reaches it. Rename `buildfile`'s \
             target or declare `v` as its param, or provider `go` must not list it"
        );
        assert_eq!(
            refused("go").to_string(),
            "provider `go` lists //lib:build@v=host, but its own target takes no arg `v`, so no \
             selection reaches it. Provider `go` must not list it, or its target must declare \
             `v` as a param"
        );
    }

    fn target(labels: &[&str], driver: &str, codegen: bool) -> (TargetSpec, TargetDef) {
        let addr = Addr::new(PkgBuf::from("p"), "t".to_string(), Default::default());
        let spec = TargetSpec {
            addr: addr.clone(),
            driver: driver.to_string(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            ..Default::default()
        };
        let def = TargetDef {
            addr,
            labels: spec.labels.clone(),
            outputs: vec![Output {
                group: "out".to_string(),
                paths: vec![Path {
                    content: Content::DirPath("p/gen".to_string()),
                    codegen_tree: if codegen {
                        CodegenMode::Copy
                    } else {
                        CodegenMode::None
                    },
                    collect: false,
                }],
            }],
            ..Default::default()
        };
        (spec, def)
    }

    /// Every way a listing can describe `(spec, meta, def)` truthfully: each
    /// field unknown or exact.
    fn honest_facts(
        spec: &TargetSpec,
        meta: Option<&TargetMeta>,
        def: &TargetDef,
    ) -> Vec<ListedFacts> {
        let mut out = Vec::new();
        for known in 0u8..1 << 5 {
            let mut f = ListedFacts::default();
            if known & 1 != 0 {
                f = f.with_labels(spec.labels.iter().cloned());
            }
            if known & 2 != 0 {
                f = f.with_driver(spec.driver.as_str());
            }
            if known & 4 != 0 {
                f = f.with_has_codegen(def_has_codegen(def));
            }
            if known & 8 != 0 {
                f = f.with_attach_hint(meta.map(TargetMeta::attach_hint).unwrap_or_default());
            }
            if known & 16 != 0 {
                f = f.with_family(meta.is_some_and(TargetMeta::is_family));
            }
            out.push(f);
        }
        out
    }

    /// The target shapes the meta can give: none, a documented one, and a
    /// family attached to a file.
    fn metas() -> Vec<Option<TargetMeta>> {
        let check = |decl: MetaDecl| TargetMeta::check(&decl).expect("valid meta").meta;
        vec![
            None,
            check(MetaDecl {
                doc: Some("Doc".to_string()),
                ..Default::default()
            }),
            check(MetaDecl {
                params: vec![("test".to_string(), None)],
                attach: vec![AttachDecl::file("a_test.go"), AttachDecl::file("*.go")],
                ..Default::default()
            }),
        ]
    }

    /// Every matcher over a small alphabet, `Not`/`And`/`Or` to depth 2.
    fn matchers() -> Vec<Matcher> {
        let atoms = vec![
            Matcher::Label("a".to_string()),
            Matcher::Label("b".to_string()),
            Matcher::Driver("bash".to_string()),
            Matcher::Driver("exec".to_string()),
            Matcher::Driver(String::new()),
            Matcher::TreeOutputTo(PkgBuf::from("")),
            Matcher::TreeOutputTo(PkgBuf::from("q")),
            Matcher::Package(PkgBuf::from("p")),
        ];
        let mut out = atoms.clone();
        for a in &atoms {
            out.push(Matcher::Not(Box::new(a.clone())));
            for b in &atoms {
                out.push(Matcher::And(vec![a.clone(), b.clone()]));
                out.push(Matcher::Or(vec![
                    a.clone(),
                    Matcher::Not(Box::new(b.clone())),
                ]));
                out.push(Matcher::Not(Box::new(Matcher::And(vec![
                    a.clone(),
                    b.clone(),
                ]))));
            }
        }
        out.push(Matcher::And(vec![]));
        out.push(Matcher::Or(vec![]));
        out
    }

    /// Invariant 2's other half: facts consistent with a target never decide
    /// differently from the target itself. Exhaustive over a small domain —
    /// every matcher above, every truthful listing, every target shape —
    /// rather than sampled.
    #[test]
    fn listed_verdict_agrees_with_resolved() {
        let mut decided = 0usize;
        for labels in [&[][..], &["a"][..], &["a", "b"][..]] {
            for driver in ["bash", "exec", "go_compile"] {
                for codegen in [false, true] {
                    let (spec, def) = target(labels, driver, codegen);
                    for meta in metas() {
                        let meta = meta.as_ref();
                        let facts = honest_facts(&spec, meta, &def);
                        for f in &facts {
                            assert!(
                                listed_differences(f, &spec, meta, Some(&def)).is_empty(),
                                "an honest listing is not a mismatch: {f:?} / {meta:?}"
                            );
                        }
                        for m in matchers() {
                            let resolved = match match_spec(&m, &spec) {
                                MatchResult::MatchShrug => match_target(&m, &spec, &def),
                                v => v,
                            };
                            assert_ne!(resolved, MatchResult::MatchShrug, "{m:?}");
                            for f in &facts {
                                let listed = m.matches_listed(&spec.addr, f);
                                if listed != MatchResult::MatchShrug {
                                    decided += 1;
                                    assert_eq!(
                                        listed, resolved,
                                        "{m:?} with {f:?} on {labels:?}/{driver}/{codegen}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(decided > 1_000, "vacuous: only {decided} listed verdicts");
    }

    #[test]
    fn differences_name_every_field_that_lies() {
        let (spec, def) = target(&["a"], "bash", true);
        let lie = ListedFacts::default()
            .with_labels(["b"])
            .with_driver("exec")
            .with_has_codegen(false);
        let family = metas().pop().flatten().expect("a family meta");
        let lie = lie.with_attach_hint(["b.go"]).with_family(false);
        let fields: Vec<ListedField> = listed_differences(&lie, &spec, Some(&family), Some(&def))
            .into_iter()
            .map(|(f, _, _)| f)
            .collect();
        assert_eq!(
            fields,
            vec![
                ListedField::Labels,
                ListedField::Driver,
                ListedField::HasCodegen,
                ListedField::AttachHint,
                ListedField::Family,
            ]
        );
        // Without the def, `has_codegen` is not compared.
        assert_eq!(
            listed_differences(&lie, &spec, Some(&family), None).len(),
            4
        );
        // Labels compare as a set.
        let shuffled = target(&["b", "a"], "bash", true).0;
        let honest = ListedFacts::default().with_labels(["a", "b", "a"]);
        assert!(listed_differences(&honest, &shuffled, None, None).is_empty());
        // A hint is a covering set: broader is honest, and no meta means no
        // entries, so a claimed family or a missing entry glob lies.
        let broader = ListedFacts::default().with_attach_hint(["**"]);
        assert!(listed_differences(&broader, &spec, Some(&family), None).is_empty());
        let by_glob = ListedFacts::default().with_attach_hint(["*.go"]);
        assert_eq!(
            listed_differences(&by_glob, &spec, Some(&family), None),
            vec![],
            "`*.go` names an entry glob and covers the literal file"
        );
        let claims_family = ListedFacts::default().with_family(true);
        assert_eq!(
            listed_differences(&claims_family, &spec, None, None)[0].0,
            ListedField::Family
        );
    }

    /// A fact-less listing whose `get` fails for any reason but its args (a
    /// Go per-platform variant whose `go list` fails) is not reported: that
    /// failure is its build's to say. Beside it, a fact-less listing whose
    /// target refuses its args is. Each listing costs one `get`, and a second
    /// pass in the same request costs none: the spec is memoized, refusal
    /// and failure alike.
    #[tokio::test]
    async fn factless_listing_failing_get_is_silent() -> anyhow::Result<()> {
        use crate::engine::Config;
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use hbuiltins::pluginstatictarget;

        let target = |addr: &str| pluginstatictarget::Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            ..Default::default()
        };
        let broken = hmodel::htaddr::parse_addr("//p:variant@v=linux")?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let provider = FaultProvider::new(
            vec![target("//p:ok"), target("//p:t@v=x")],
            Faults {
                facts_unknown: true,
                // `get` refuses `//p:t@v=x`'s `v`.
                address_args: Some(vec![]),
                broken: vec![broken.clone()],
                ..Default::default()
            },
        )?;
        let gets = provider.gets();
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let all = Matcher::PackagePrefix(PkgBuf::from(""));
        for pass in 0..2 {
            let mismatches = Arc::clone(&engine)
                .listed_fact_mismatches(Arc::clone(&rs), &all, Discovery::Complete)
                .await?;
            let reported: Vec<String> = mismatches
                .iter()
                .map(|m| match m {
                    ListedFactMismatch::ArgsRefused { addr, .. } => addr.format(),
                    other => panic!("pass {pass}: {other}"),
                })
                .collect();
            assert_eq!(reported, ["//p:t@v=x"], "pass {pass}");

            let mut got: Vec<String> = gets.addrs().iter().map(Addr::format).collect();
            got.sort();
            assert_eq!(
                got,
                ["//p:ok", "//p:t@v=x", "//p:variant@v=linux"],
                "pass {pass}: one get per listing, none again"
            );
        }
        Ok(())
    }

    /// A cancellation during a fact-less listing's `get` is no failure of
    /// that target: the check returns the cancellation, as on the fact path,
    /// rather than an empty report a cancelled `heph validate` would print
    /// and exit 0 on. Under keep-going it records no gap either.
    #[tokio::test]
    async fn factless_listing_cancelled_get_propagates() -> anyhow::Result<()> {
        use crate::engine::Config;
        use crate::engine::discovery::{Gaps, Stage};
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use hbuiltins::pluginstatictarget;
        use std::time::Duration;

        for keep_going in [false, true] {
            let started = Arc::new(tokio::sync::Notify::new());
            let root = hcore::fsutil::tempdir()?;
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root.path())
            })?;
            let provider = FaultProvider::new(
                vec![pluginstatictarget::Target {
                    addr: "//p:ok".to_string(),
                    driver: "exec".to_string(),
                    ..Default::default()
                }],
                Faults {
                    facts_unknown: true,
                    cancel_at: Some((Stage::Spec, "//p:ok".to_string(), Arc::clone(&started))),
                    ..Default::default()
                },
            )?;
            engine.register_provider(move |_| Box::new(provider))?;
            let engine = Arc::new(engine);

            let gaps = Gaps::new("//...");
            let discovery = if keep_going {
                Discovery::KeepGoing(gaps.clone())
            } else {
                Discovery::Complete
            };
            let rs = engine.new_state();
            let check = tokio::spawn({
                let (engine, rs) = (Arc::clone(&engine), Arc::clone(&rs));
                async move {
                    let all = Matcher::PackagePrefix(PkgBuf::from(""));
                    engine.listed_fact_mismatches(rs, &all, discovery).await
                }
            });
            started.notified().await;
            rs.ctoken().cancel();
            let res = tokio::time::timeout(Duration::from_secs(10), check).await??;
            let err = res
                .err()
                .unwrap_or_else(|| panic!("keep_going={keep_going}: a cancelled check reported"));
            assert!(
                hplugin::error::is_cancelled(&err),
                "keep_going={keep_going}: not a cancellation: {err:#}"
            );
            assert!(
                gaps.is_empty(),
                "keep_going={keep_going}: {:?}",
                gaps.report()
            );
        }
        Ok(())
    }
}
