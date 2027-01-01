//! Listed facts: what a provider's `list` says about each target without
//! `get`, how far the engine trusts it, and `heph validate`'s check that it is
//! true.
//!
//! The walks trust a listed **No**: a candidate whose merged facts rule it out
//! is dropped and never resolved. This holds on selection walks and in the dep
//! set of a query target. A listed **Yes** is only a candidate, whose existence
//! is confirmed as for any other. Nothing on the build path checks the facts,
//! because a check would cost the `get` that they save. This module compares
//! them with the specs and defs they describe.
//!
//! One reader also trusts a listed Yes: `heph inspect labels`
//! (`LabelSource::Listed`) collects each candidate's listed labels without
//! confirming that the candidate exists. It therefore prints a label that only
//! an unresolvable listing carries. It never selects or builds. `--exact`
//! (`LabelSource::Resolved`) gives the exact answer.

use crate::engine::Engine;
use crate::engine::discovery::{Discovery, GapScope, Stage, is_cancellation, provider_of};
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::params::refused_arg;
use crate::engine::provider::TargetSpec;
use crate::engine::query::{Candidate, skip_unresolvable};
use crate::engine::request_state::RequestState;
use crate::engine::result::{EngineProviderExecutor, codegen_modes};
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
/// The front end sets it per request: the CLI maps `HEPH_NO_LISTED_FACTS=1` to
/// [`Ignore`](Self::Ignore). The engine never reads it from the environment. It
/// is in no cache key on purpose. The dep set of a query target is already in
/// its def hash, so a key moves only when trust changes the dep set, and only a
/// wrong fact can do that.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListedFactsTrust {
    /// A listed No drops a candidate without `get`.
    #[default]
    Trust,
    /// Every candidate that a fact would decide is resolved instead.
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

/// Whether any path in the def's outputs is codegen, which is what a listed
/// `has_codegen` claims. `support_files` don't count.
pub fn def_has_codegen(def: &TargetDef) -> bool {
    let (copy, in_place) = codegen_modes(def);
    copy || in_place
}

/// A listed fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListedField {
    Labels,
    Driver,
    HasCodegen,
    HasCopy,
    AttachHint,
    Family,
}

impl fmt::Display for ListedField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Labels => "labels",
            Self::Driver => "driver",
            Self::HasCodegen => "has_codegen",
            Self::HasCopy => "has_copy",
            Self::AttachHint => "attach_hint",
            Self::Family => "family",
        })
    }
}

/// Every known field of `facts` that differs from what the target resolved
/// to, as `(field, listed, resolved)`. `meta` is the `get` response's
/// `meta`. `def` is `None` when it was not resolved, and then `has_codegen` and
/// `has_copy` are not compared.
///
/// A listed `attach_hint` is a covering set, not an exact one. It is wrong only
/// when it does not cover a file that the entries can match
/// ([`hattach::hint_covers`]), because a "no" from it is trusted.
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
    if let Some(def) = def {
        let (has_copy, _) = codegen_modes(def);
        for (field, listed, resolved) in [
            (
                ListedField::HasCodegen,
                facts.has_codegen(),
                def_has_codegen(def),
            ),
            (ListedField::HasCopy, facts.has_copy(), has_copy),
        ] {
            if let Some(listed) = listed.filter(|listed| *listed != resolved) {
                out.push((field, listed.to_string(), resolved.to_string()));
            }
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

/// How to stop acting on listed facts. Every message that reports a wrong fact
/// carries it: the warning a walk logs when a resolved target differs from its
/// listed facts, and `heph validate`.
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
    /// listing of that exact addr, else by all of its listings of the name).
    /// So this one's facts decide together with the resolver's, or alone if
    /// the resolver does not list the name.
    NotResolver {
        addr: Addr,
        provider: String,
        resolved_by: String,
    },
    /// A listing whose target refuses its args: the target that answers the
    /// name takes no `arg` (typically another provider's target of the same
    /// name, which declares no such param). Selections skip it like an addr
    /// that no provider answers (`skip_unresolvable`). A command that names it
    /// directly fails.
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
            // No `KILL_SWITCH_HINT`, because the switch changes nothing here. A
            // listing whose target refuses its args is skipped on its `get`
            // (`skip_unresolvable`), whether or not facts are trusted.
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
    /// Lists each package `m` can reach and resolves every listed entry,
    /// without trusting any listed fact. Each listing costs one `get`, memoized
    /// across the providers that list the same addr. An entry that no provider
    /// resolves does not exist, so no fact about it can be wrong.
    ///
    /// Selections also skip an entry whose target refuses its args. This check
    /// reports it ([`ListedFactMismatch::ArgsRefused`]), with facts or without,
    /// because a provider listed it and nothing else reports it. That refusal
    /// is the only thing checked for a listing without facts.
    ///
    /// Under [`Discovery::KeepGoing`] a package or candidate that cannot be
    /// read is recorded and skipped, as in the walks of the other checks.
    pub async fn listed_fact_mismatches(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        m: &Matcher,
        discovery: Discovery,
    ) -> anyhow::Result<Vec<ListedFactMismatch>> {
        let gaps = discovery.gaps().cloned();
        let pkgs = self.packages(m, &rs).await?;
        // One executor serves the whole walk, as in `query`: it holds only the
        // engine handle and the request.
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
        // With a sink, the scan keeps going, as the walks do. A failed probe is
        // recorded as the walks' probe skip and a failed `list` as their
        // listing skip, each under the provider that failed, so the shared sink
        // counts each failure once. The other providers' listings are still
        // checked.
        let mut scan = Arc::clone(&self)
            .scan_package(rs, executor, pkg.clone(), gaps.is_some())
            .await?;
        if let Some(gaps) = gaps {
            scan.record_skips(rs, gaps);
        }

        // Each provider's own claims, one per distinct (provider, addr,
        // facts). A provider that lists an addr twice with the same facts makes
        // one claim, and with different facts two. A listing with no facts is
        // checked only for the refusal of its args.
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
            // Every selection skips such a target, so nothing else reports it.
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
            // Without facts, only the refusal is checked. The target's build
            // reports any other failure. A cancellation is not a failure of
            // this target. It ends the check, as on the fact path below, so an
            // interrupted validate never reports a partial walk as complete.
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
            // A family (a target with a required param) has no def:
            // `get_def` refuses it. Its listed `has_codegen` and `has_copy` are
            // not checked, as for any def that does not resolve.
            let family = spec
                .meta
                .as_deref()
                .is_some_and(hplugin::provider::TargetMeta::is_family);
            let of_def = facts.has_codegen().or(facts.has_copy());
            let def = if of_def.is_some() && !family {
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
    use hmodel::htmatcher::CodegenKind;
    use hmodel::htpkg::PkgBuf;
    use hplugin::provider::{AttachDecl, MetaDecl, TargetMeta};

    /// Pins the whole message `heph validate` prints for a wrong field. A user
    /// reads it to find the provider and how to stop trusting listed facts.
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

    /// Pins what `heph validate` prints for a listing that selections skip
    /// because its target refuses its args. The message names the arg, the
    /// provider whose target answers, and the possible fixes. The fixes differ
    /// between another provider's target and the lister's own.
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

    fn target(labels: &[&str], driver: &str, codegen: CodegenMode) -> (TargetSpec, TargetDef) {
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
                    codegen_tree: codegen,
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
        for known in 0u8..1 << 6 {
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
            if known & 32 != 0 {
                f = f.with_has_copy(codegen_modes(def).0);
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
            Matcher::Codegen(CodegenKind::Copy),
            Matcher::Codegen(CodegenKind::InPlace),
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

    /// Facts that are true of a target never decide differently from the target
    /// itself. The test covers a small domain completely: every matcher above,
    /// every truthful listing and every target shape.
    #[test]
    fn listed_verdict_agrees_with_resolved() {
        let mut decided = 0usize;
        for labels in [&[][..], &["a"][..], &["a", "b"][..]] {
            for driver in ["bash", "exec", "go_compile"] {
                for codegen in [
                    CodegenMode::None,
                    CodegenMode::Copy,
                    CodegenMode::in_place(true),
                ] {
                    let (spec, def) = target(labels, driver, codegen.clone());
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
                                        "{m:?} with {f:?} on {labels:?}/{driver}/{codegen:?}"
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
        let (spec, def) = target(&["a"], "bash", CodegenMode::Copy);
        let lie = ListedFacts::default()
            .with_labels(["b"])
            .with_driver("exec")
            .with_has_codegen(false)
            .with_has_copy(false);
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
                ListedField::HasCopy,
                ListedField::AttachHint,
                ListedField::Family,
            ]
        );
        // Without the def, `has_codegen` and `has_copy` are not compared.
        assert_eq!(
            listed_differences(&lie, &spec, Some(&family), None).len(),
            4
        );
        // Labels compare as a set.
        let shuffled = target(&["b", "a"], "bash", CodegenMode::Copy).0;
        let honest = ListedFacts::default().with_labels(["a", "b", "a"]);
        assert!(listed_differences(&honest, &shuffled, None, None).is_empty());
        // A hint is a covering set, so a broader hint is true. No meta means no
        // entries, so a claimed family is false, as is a hint that misses an
        // entry's glob.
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

    /// A listing without facts whose `get` fails for a reason other than its
    /// args (a Go per-platform variant whose `go list` fails) is not reported,
    /// because its build reports that failure. A listing without facts whose
    /// target refuses its args is reported. Each listing costs one `get`. A
    /// second pass in the same request costs none, because the result is
    /// memoized for refusals and failures too.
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

    /// A cancellation during the `get` of a listing without facts is not a
    /// failure of that target. The check returns the cancellation, as on the
    /// fact path. Otherwise a cancelled `heph validate` prints an empty report
    /// and exits 0. Under keep-going it records no gap either.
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
