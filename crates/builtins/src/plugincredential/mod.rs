//! The `credential` driver: declares what identity is needed, how it may be
//! obtained, and the shape it is presented in.
//!
//! A credential is a target for the same reasons a `scratch` is. Settings live in
//! exactly one place, so two consumers cannot disagree about which role to
//! assume; the address gives packages, visibility and `heph query revdeps` for
//! free; and `heph auth status` has something to enumerate. Inline credential
//! config on each consumer would make "which credentials does this workspace
//! need?" an unanswerable question.
//!
//! The contract everything here follows from:
//!
//! > A credential grants **access**; it is not an **input**. A target's outputs
//! > must be identical whichever identity satisfied its credential requirement.
//!
//! This driver is only the **declaration**. It has no inputs, no outputs, never
//! executes, and is never cached as a target — `parse` returns a def and `run` is
//! inert. The chain walk, the acquisition, the store and the presentation all
//! live in the engine, on behalf of the targets that reference it.
//!
//! # Why the parsing lives here rather than in the engine
//!
//! Same reason as `scratch`: the engine reads a declaration from its *spec
//! config* (a `raw_def` is opaque to the host by contract), so host and driver
//! must agree about what a declaration means. Reading it through the same
//! function both call is what makes that agreement structural.

pub mod functions;
pub mod present;
pub mod source;

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse, RunRequest, RunResponse, targetdef::TargetDef,
};
use std::sync::Arc;
use std::time::Duration;
use xxhash_rust::xxh3::Xxh3;

pub use present::{Dialect, Helper, Presentation};
pub use source::{SourceDecl, SourceKind, When};

/// The name BUILD files select the credential driver by: local name
/// `credential` in the builtin `auth` plugin (which also ships `heph.auth.*`).
pub const DRIVER_NAME: &str = "auth.credential";

/// A parsed credential declaration.
///
/// Public because the engine reads these settings when a consumer references the
/// target — but note it reads them from the *spec config*, not from here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CredentialDef {
    /// The ordered chain. The first applicable source is the source.
    pub sources: Vec<SourceDecl>,
    /// The presentation used by any source that does not override it.
    pub present: Option<Presentation>,
    /// A declared lifetime, for material whose source reports none.
    ///
    /// Set it *under* the true lifetime, never at it. Without one, material with
    /// no expiry is never written to the disk cache — a one-hour session token
    /// cached for an hour is a convenience; a long-lived API token written to
    /// `<home>/auth/` is a durable secret at rest that nothing will ever clean up.
    #[serde(serialize_with = "ser_ttl")]
    pub ttl: Option<Duration>,
}

fn ser_ttl<S: serde::Serializer>(v: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(d) => s.serialize_some(&d.as_secs()),
        None => s.serialize_none(),
    }
}

impl CredentialDef {
    /// The presentation a given source uses: its own override, or the
    /// credential's.
    ///
    /// A source's override exists because a token file and a key pair are
    /// genuinely different shapes — which is forced by the domain rather than
    /// chosen. When the sources agree, `present` on the credential says so once.
    pub fn presentation_for<'a>(
        &'a self,
        source: &'a SourceDecl,
    ) -> anyhow::Result<&'a Presentation> {
        source
            .present
            .as_ref()
            .or(self.present.as_ref())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "the {} source has no presentation, and the credential declares none — add \
                     `present = …` to the credential, or to this source if its material has a \
                     different shape from the others",
                    source.label()
                )
            })
    }
}

/// Parse and validate a credential declaration straight from a target spec.
///
/// The engine calls this when a consumer references a credential. Reading the
/// spec config — which *is* host-visible — through the same function the driver
/// uses keeps one implementation of the parsing and validation rules.
/// The `credential` driver's config, as the author writes it.
///
/// `#[derive(Spec)]` owns the key set, the per-field decoding, the unknown-key
/// refusal and the LSP schema — so the parser and the schema are one thing, and
/// the doc comments below are what `heph inspect schema` prints. Only the two
/// fields whose *shape* the derive cannot express carry a `parse` function:
/// `sources` is an ordered heterogeneous list, and `ttl` is a duration grammar.
#[derive(hplugin::htspec::Spec)]
struct CredentialSpec {
    /// Ordered ways to obtain this credential. Each is a target address or a
    /// `heph.auth.*` constructor. The first *applicable* source is the source:
    /// an acquire failure is terminal, not a fallthrough, so a misconfigured
    /// role in CI cannot silently fall back to an ambient identity.
    #[spec(required, parse = parse_sources, ty = ParamType::list(functions::source_entry_ty()))]
    sources: Vec<SourceDecl>,
    /// How the material reaches a consumer: `env` (name → template), `files`
    /// (name → content template, written 0600 and deleted at run end) and/or
    /// `helper` (a callback protocol — aws, gcp, docker, git, kubernetes). May
    /// instead be set per source, which is required when two sources yield
    /// different material shapes. A presentation carries material and handles
    /// only: anything that selects content (a region, an account, a project) is
    /// an ordinary hashed input on the consumer.
    #[spec(parse = parse_present, ty = functions::presentation_ty())]
    present: Option<Presentation>,
    /// A declared lifetime (`55m`, `6h`) for material whose source reports none.
    /// Set it under the true lifetime, never at it. Without it, material with no
    /// expiry is never written to the disk cache.
    #[spec(parse = parse_ttl, ty = ParamType::String)]
    ttl: Option<Duration>,
}

/// An ordered, heterogeneous list: each entry is a bare address or a
/// `heph.auth.*` dict, and the index is part of every diagnostic.
fn parse_sources(v: &Value) -> anyhow::Result<Vec<SourceDecl>> {
    let Value::List(items) = v else {
        anyhow::bail!(
            "credential `sources` must be a list of sources, got {v:?} — the list is ordered, \
             and the order is the whole point"
        );
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| SourceDecl::parse(item).with_context(|| format!("sources[{i}]")))
        .collect()
}

fn parse_present(v: &Value) -> anyhow::Result<Option<Presentation>> {
    match v {
        Value::Null() => Ok(None),
        other => Presentation::parse(other).map(Some),
    }
}

fn parse_ttl(v: &Value) -> anyhow::Result<Option<Duration>> {
    let Some(raw) = <Option<String> as hplugin::htspec::FromSpecValue>::from_spec_value(v)? else {
        return Ok(None);
    };
    let ttl = hcore::units::parse_duration(&raw).context("credential `ttl`")?;
    // Expiry is kept in whole seconds (`expires_at`), and so is the def's
    // `ttl`: a sub-second part would be dropped from both, and `1s500ms`
    // would hash as `1s`. A lifetime that fine is a false precision.
    if ttl.subsec_nanos() != 0 {
        anyhow::bail!("credential `ttl` {raw:?} must be a whole number of seconds");
    }
    Ok(Some(ttl))
}

/// The AWS sections a presentation claims, for a message: `` `[default]`,
/// `[profile ecr]` ``, or "no AWS profile".
fn describe_aws_profiles(profiles: &std::collections::BTreeSet<&str>) -> String {
    if profiles.is_empty() {
        return "no AWS profile".to_string();
    }
    profiles
        .iter()
        .map(|p| {
            if *p == present::AWS_DEFAULT_PROFILE {
                "`[default]`".to_string()
            } else {
                format!("`[profile {p}]`")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn parse_declaration(spec: &hplugin::provider::TargetSpec) -> anyhow::Result<CredentialDef> {
    let CredentialSpec {
        sources,
        present,
        ttl,
    } = CredentialSpec::from(&spec.config)
        .context("a `credential` target takes `sources`, `present` and `ttl`")?;

    if sources.is_empty() {
        anyhow::bail!(
            "a `credential` target needs at least one entry in `sources` — a credential with an \
             empty chain can never be acquired anywhere"
        );
    }

    let def = CredentialDef {
        sources,
        present,
        ttl,
    };
    // A source that overrides nothing and a credential that presents nothing
    // between them leave a consumer with no identity. Caught here so the failure
    // names the declaration rather than surfacing as a 403 from a tool.
    //
    // And every source presents the same AWS profiles. A CI source presenting
    // `[profile ecr]` beside a laptop source presenting `[default]` makes one
    // target select a different section, or none, depending on where it runs.
    let mut first: Option<(usize, std::collections::BTreeSet<&str>)> = None;
    for (i, s) in def.sources.iter().enumerate() {
        let profiles = def
            .presentation_for(s)
            .with_context(|| format!("sources[{i}]"))?
            .aws_profiles();
        match &first {
            None => first = Some((i, profiles)),
            Some((j, theirs)) if *theirs != profiles => {
                let other = def
                    .sources
                    .get(*j)
                    .map(SourceDecl::label)
                    .unwrap_or_default();
                anyhow::bail!(
                    "sources[{j}] {other} presents {} and sources[{i}] {} presents {}. Every \
                     source of one credential presents the same AWS profiles, or a target \
                     selects a different identity in CI from the one it selects on a laptop — \
                     give both the same `profile` (and `default`)",
                    describe_aws_profiles(theirs),
                    s.label(),
                    describe_aws_profiles(&profiles)
                );
            }
            Some(_) => {}
        }
    }
    Ok(def)
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "credential".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema {
            // `mentions_deferred` reads the *declared* field types, and it does
            // not follow a nested `SpecStruct` — `present` is an
            // `Option<Presentation>`, whose `env`/`files` are the maps of
            // `Deferred<String>` that actually take a reference. So the one bit
            // the wire carries is set here, next to the derive that computes the
            // rest, the same way `bash` overrides it in the other direction.
            accepts_deferred: true,
            ..CredentialSpec::schema()
        }
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let def = parse_declaration(&req.target_spec)
            .with_context(|| format!("credential {}", req.target_spec.addr))?;

        // The def hash covers the declaration so the graph sees a target that
        // changes when its config does. It does NOT reach any consumer's
        // `hashin`: a credential is referenced with `hashed: false`, precisely
        // because a target's outputs must be identical whichever identity
        // satisfied its requirement.
        //
        // Serialized rather than field-by-field because the declaration is a
        // tree, and a hand-written walk of it would be one more place for the
        // hash and the type to drift apart. Nothing secret is in it: a
        // declaration says how to obtain material, never what the material is.
        let mut h = Xxh3::new();
        h.update(req.target_spec.addr.format().as_bytes());
        h.update(
            serde_json::to_vec(&def)
                .context("hash credential declaration")?
                .as_slice(),
        );
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                hash,
                // Never cached as a target (the default `CacheConfig::off()`).
                // Material has a lifetime of its own, managed by the credential
                // store, which is a different thing.
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        // Reachable and not an error, exactly as for `scratch`: resolving a
        // declaration directly (`heph run //auth:aws`) executes it like any other
        // target, and a declaration is inert by construction. Acquiring material
        // here would be wrong twice over — it would put a secret behind an
        // ordinary `run`, and it would make a build sign someone in.
        Ok(RunResponse::default())
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        self.run(req, ctoken).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htaddr::Addr;
    use hmodel::htpkg::PkgBuf;
    use std::collections::{BTreeMap, HashMap};

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }
    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }
    fn list(vs: Vec<Value>) -> Value {
        Value::List(vs)
    }

    fn spec(config: &[(&str, Value)]) -> hplugin::provider::TargetSpec {
        hplugin::provider::TargetSpec {
            addr: Addr::new(PkgBuf::from("auth"), "aws".to_string(), BTreeMap::new()),
            driver: DRIVER_NAME.to_string(),
            config: config
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<HashMap<_, _>>(),
            ..Default::default()
        }
    }

    #[test]
    fn the_acceptance_declaration_parses() {
        let def = parse_declaration(&spec(&[(
            "sources",
            list(vec![
                map(&[
                    ("kind", s("oidc")),
                    ("provider", s("github_actions")),
                    ("audience", s("sts.amazonaws.com")),
                    (
                        "present",
                        map(&[
                            ("files", map(&[("token", s("${id_token}"))])),
                            (
                                "env",
                                map(&[
                                    ("AWS_WEB_IDENTITY_TOKEN_FILE", s("${file:token}")),
                                    ("AWS_ROLE_ARN", s("arn:aws:iam::1:role/deployer")),
                                ]),
                            ),
                        ]),
                    ),
                ]),
                map(&[
                    ("kind", s("exec")),
                    (
                        "run",
                        list(vec![s("aws"), s("configure"), s("export-credentials")]),
                    ),
                    ("present", map(&[("helper", s("aws"))])),
                ]),
            ]),
        )]))
        .expect("parse");
        assert_eq!(def.sources.len(), 2);
        assert_eq!(def.sources[0].label(), "oidc(github_actions)");
        assert_eq!(def.sources[1].label(), "exec(aws)");
        // The CI half's role variables and the laptop half's callback are both
        // `[default]`, which is why the two may share one credential.
        for src in &def.sources {
            let p = def.presentation_for(src).expect("presentation");
            assert_eq!(
                p.aws_profiles(),
                std::collections::BTreeSet::from([present::AWS_DEFAULT_PROFILE]),
                "{}",
                src.label()
            );
        }
    }

    /// The sources of one credential present the same AWS profiles: a CI
    /// source on `[profile ecr]` beside a laptop source on `[default]` would
    /// make one target pick a different section in each environment.
    #[test]
    fn every_source_of_a_credential_presents_the_same_aws_profiles() {
        let oidc = |helper: Vec<(&str, Value)>| {
            let mut h = vec![
                ("dialect", s("aws")),
                ("role", s("arn:aws:iam::1:role/ecr")),
                ("session_name", s("heph")),
            ];
            h.extend(helper);
            map(&[
                ("kind", s("oidc")),
                ("provider", s("github_actions")),
                ("audience", s("sts.amazonaws.com")),
                (
                    "present",
                    map(&[
                        ("files", map(&[("token", s("${id_token}"))])),
                        ("helper", map(&h)),
                    ]),
                ),
            ])
        };
        let exec = |helper: Vec<(&str, Value)>| {
            let mut h = vec![("dialect", s("aws"))];
            h.extend(helper);
            map(&[
                ("kind", s("exec")),
                ("run", list(vec![s("aws"), s("configure")])),
                ("present", map(&[("helper", map(&h))])),
            ])
        };

        let err = parse_declaration(&spec(&[(
            "sources",
            list(vec![oidc(vec![("profile", s("ecr"))]), exec(vec![])]),
        )]))
        .expect_err("`[profile ecr]` in CI, `[default]` on a laptop");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("sources[0] oidc(github_actions) presents `[profile ecr]`"),
            "{msg}"
        );
        assert!(
            msg.contains("sources[1] exec(aws) presents `[default]`"),
            "{msg}"
        );

        // `default = True` on one half only is a different set too.
        parse_declaration(&spec(&[(
            "sources",
            list(vec![
                oidc(vec![("profile", s("ecr")), ("default", Value::Bool(true))]),
                exec(vec![("profile", s("ecr"))]),
            ]),
        )]))
        .expect_err("`default` on one half only");

        // docs/CREDENTIALS.md, "Two AWS accounts on one target": both halves
        // on `[profile ecr]`.
        parse_declaration(&spec(&[(
            "sources",
            list(vec![
                oidc(vec![("profile", s("ecr"))]),
                exec(vec![("profile", s("ecr"))]),
            ]),
        )]))
        .expect("both halves present `[profile ecr]`");
    }

    #[test]
    fn an_empty_chain_is_rejected() {
        let err = parse_declaration(&spec(&[("sources", list(vec![]))])).expect_err("must fail");
        assert!(format!("{err:#}").contains("at least one"), "{err:#}");
    }

    #[test]
    fn a_source_with_no_presentation_anywhere_is_rejected_at_the_declaration() {
        let err = parse_declaration(&spec(&[(
            "sources",
            list(vec![map(&[("kind", s("env")), ("names", s("TOKEN"))])]),
        )]))
        .expect_err("must fail");
        assert!(format!("{err:#}").contains("no presentation"), "{err:#}");
    }

    #[test]
    fn a_credential_level_presentation_covers_every_source() {
        let def = parse_declaration(&spec(&[
            (
                "sources",
                list(vec![
                    map(&[("kind", s("env")), ("names", s("TOKEN"))]),
                    s("//auth:other"),
                ]),
            ),
            ("present", map(&[("env", map(&[("T", s("${token}"))]))])),
            ("ttl", s("55m")),
        ]))
        .expect("parse");
        assert_eq!(def.ttl, Some(Duration::from_secs(3300)));
        for src in &def.sources {
            def.presentation_for(src)
                .expect("every source is covered by the credential's presentation");
        }
    }

    /// `ttl` reads the shared duration grammar, but not its `ms`: expiry and
    /// the def's `ttl` are whole seconds, so `1s500ms` would act and hash as
    /// `1s`. A whole number of seconds written in `ms` is still one.
    #[test]
    fn a_ttl_with_a_sub_second_part_is_refused() {
        let ttl = |t: &str| {
            parse_declaration(&spec(&[
                (
                    "sources",
                    list(vec![map(&[("kind", s("env")), ("names", s("TOKEN"))])]),
                ),
                ("present", map(&[("env", map(&[("T", s("${token}"))]))])),
                ("ttl", s(t)),
            ]))
        };
        for bad in ["500ms", "1s500ms"] {
            let err = ttl(bad).expect_err(bad);
            assert!(
                format!("{err:#}").contains("whole number of seconds"),
                "{bad}: {err:#}"
            );
        }
        assert_eq!(
            ttl("2000ms").expect("2000ms").ttl,
            Some(Duration::from_secs(2))
        );
    }

    #[tokio::test]
    async fn the_def_hash_moves_with_the_declaration_and_never_holds_material() {
        use hplugin::driver::Driver as _;
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let parse = async |ttl: &str| {
            Driver
                .parse(
                    ParseRequest {
                        request_id: "r".to_string(),
                        target_spec: Arc::new(spec(&[
                            (
                                "sources",
                                list(vec![map(&[("kind", s("env")), ("names", s("TOKEN"))])]),
                            ),
                            ("present", map(&[("env", map(&[("T", s("${token}"))]))])),
                            ("ttl", s(ttl)),
                        ])),
                    },
                    &ctoken,
                )
                .await
                .expect("parse")
                .target_def
                .hash
        };
        assert_ne!(parse("55m").await, parse("6h").await);
    }

    #[tokio::test]
    async fn a_declaration_declares_and_does_not_execute() {
        use hplugin::driver::Driver as _;
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let res = Driver
            .parse(
                ParseRequest {
                    request_id: "r".to_string(),
                    target_spec: Arc::new(spec(&[
                        (
                            "sources",
                            list(vec![map(&[("kind", s("env")), ("names", s("TOKEN"))])]),
                        ),
                        ("present", map(&[("env", map(&[("T", s("${token}"))]))])),
                    ])),
                },
                &ctoken,
            )
            .await
            .expect("parse")
            .target_def;
        assert!(res.inputs.is_empty(), "a declaration has no inputs");
        assert!(res.outputs.is_empty(), "a declaration has no outputs");
        assert!(!res.cache.enabled, "material is not a build artifact");
    }
}
