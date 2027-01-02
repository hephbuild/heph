//! The `credential` driver: declares what identity is needed, how it may be
//! obtained, and the shape it is presented in.
//!
//! A credential is a target for the same reasons a `scratch` is:
//!
//! - Its settings are in one place, so two consumers cannot disagree about which
//!   role to assume.
//! - Its address gives it packages, visibility and `heph query revdeps`.
//! - `heph auth status` can list every credential the workspace needs. It could
//!   not if each consumer held its own inline config.
//!
//! Everything here follows from this contract:
//!
//! > A credential grants **access**; it is not an **input**. A target's outputs
//! > must be identical whichever identity satisfied its credential requirement.
//!
//! This driver is only the **declaration**. It has no inputs and no outputs, and
//! is never cached as a target: `parse` returns a def and `run` does nothing.
//! The engine walks the chain, acquires, stores and presents the material, for
//! the targets that reference the credential.
//!
//! # Why the parsing is here and not in the engine
//!
//! The reason is the same as for `scratch`. The engine reads a declaration from
//! its *spec config*, because a `raw_def` is opaque to the host. So host and
//! driver must agree about what a declaration means, and they do because both
//! call the same function.

pub mod functions;
pub mod present;
pub mod presenters;
pub mod requests;
pub mod source;
pub mod sources;

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    NetworkCheck, NetworkCheckRequest, ParseRequest, ParseResponse, RunRequest, RunResponse,
    targetdef::TargetDef,
};
use std::sync::Arc;
use std::time::Duration;
use xxhash_rust::xxh3::Xxh3;

pub use present::{Helper, Presentation, PresenterCall};
pub use source::{SourceDecl, SourceKind, When};

/// The name BUILD files select the credential driver by: local name
/// `credential` in the builtin `auth` plugin (which also ships `heph.auth.*`).
pub const DRIVER_NAME: &str = "auth.credential";

/// A parsed credential declaration.
///
/// Public because the engine reads these settings when a consumer references the
/// target. It parses them from the *spec config* with [`parse_declaration`], not
/// from the driver's `raw_def`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CredentialDef {
    /// The ordered chain. The first applicable source is the source.
    pub sources: Vec<SourceDecl>,
    /// The presentation used by any source that does not override it.
    pub present: Option<Presentation>,
    /// A declared lifetime, for material whose source reports none.
    ///
    /// Set it *under* the true lifetime, never at it. Without one, material with
    /// no expiry is never written to the disk cache. A long-lived API token in
    /// `<home>/auth/` would be a secret on disk that nothing ever deletes.
    #[serde(serialize_with = "ser_ttl")]
    pub ttl: Option<Duration>,
    /// Whether material may be written to the disk tier (`<home>/auth/`).
    /// `false` keeps it in the acquiring process's memory only, so each `heph`
    /// acquires it again. Everything derived from it is kept in memory only too.
    ///
    /// Not serialized, so it reaches no hash, not even the def hash. It says
    /// where material is kept, never which identity it is for or what it is.
    #[serde(skip)]
    pub persist: bool,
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
    /// A source can override it because sources can yield different shapes, such
    /// as a token file and a key pair. When the sources agree, one `present` on
    /// the credential is enough.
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

/// The `credential` driver's config, as the author writes it.
///
/// `#[derive(Spec)]` makes the key set, the decoding of each field, the refusal
/// of unknown keys and the LSP schema, so the parser and the schema cannot
/// differ. `heph inspect schema` prints the doc comments below. A field has a
/// `parse` function when the derive cannot express its shape: `sources` is an
/// ordered list of mixed kinds, and `ttl` is a duration.
#[derive(hplugin::htspec::Spec)]
struct CredentialSpec {
    /// Ordered ways to obtain this credential. Each is a target address or a
    /// `heph.auth.*` constructor. The first *applicable* source is the one used.
    /// If it fails to acquire, the credential fails and no later source is
    /// tried, so a misconfigured role in CI cannot silently fall back to an
    /// ambient identity.
    #[spec(required, parse = parse_sources, ty = ParamType::list(functions::source_entry_ty()))]
    sources: Vec<SourceDecl>,
    /// How the material reaches a consumer: `env` (name → template), `files`
    /// (name → content template, written 0600 and deleted at run end) and/or
    /// `helper` (a callback protocol a plugin's presenter speaks). It can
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
    /// Whether acquired material may be written to the disk tier
    /// (`<home>/auth/`, 0600) for later `heph` processes. `False` keeps it in
    /// the acquiring process's memory only: each `heph` acquires it again, and
    /// what is derived from it (a delegation to it, a producer or source that
    /// uses it) is not written either. Default `True`.
    #[spec(default = true)]
    persist: bool,
}

/// An ordered list whose entries are a bare address or a `heph.auth.*` dict.
/// Every error names the index of its entry.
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
    Ok(Some(
        hcore::units::parse_duration(&raw).context("credential `ttl`")?,
    ))
}

/// Parse and validate a credential declaration from a target spec.
///
/// The engine calls this when a consumer references a credential, and the
/// driver calls it in `parse`, so the rules have one implementation.
pub fn parse_declaration(spec: &hplugin::provider::TargetSpec) -> anyhow::Result<CredentialDef> {
    let CredentialSpec {
        sources,
        present,
        ttl,
        persist,
    } = CredentialSpec::from(&spec.config)
        .context("a `credential` target takes `sources`, `present`, `ttl` and `persist`")?;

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
        persist,
    };
    // If neither a source nor the credential has a presentation, a consumer gets
    // no identity. The check is here so that the error names the declaration.
    // Otherwise the user sees only a 403 from a tool.
    for (i, s) in def.sources.iter().enumerate() {
        def.presentation_for(s)
            .with_context(|| format!("sources[{i}]"))?;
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
            // The derive cannot compute this one. `mentions_deferred` reads the
            // *declared* field types and does not follow a nested `SpecStruct`.
            // `present` is an `Option<Presentation>`, and the fields that take
            // a reference are the `Deferred<String>` maps inside it.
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

        // The def hash covers the declaration, so the target changes when its
        // config does. It does NOT reach any consumer's `hashin`: a credential is
        // referenced with `hashed: false`, because a target's outputs must be
        // identical whichever identity satisfied its requirement.
        //
        // The hash covers the serialized tree, because a hand-written walk could
        // miss a field of the type. Nothing secret is in it: a declaration says
        // how to obtain material, never what the material is.
        let mut h = Xxh3::new();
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
                // The credential store keeps the material, which has a lifetime
                // of its own.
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
        // Reachable and not an error, as for `scratch`: `heph run //auth:cloud`
        // executes a declaration like any other target, and there is nothing to
        // do. It must not acquire material: an ordinary `run` would then produce
        // a secret, and a build would sign someone in.
        Ok(RunResponse::default())
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        self.run(req, ctoken).await
    }

    /// Each source of a credential connects in its own way: some from heph, and
    /// some through a command.
    async fn check_network(
        &self,
        _req: NetworkCheckRequest<'_>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        Ok(NetworkCheck::refused(
            "a credential connects only for a sign-in, and a check does not sign in",
        ))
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
            addr: Addr::new(PkgBuf::from("auth"), "cloud".to_string(), BTreeMap::new()),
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
                    ("audience", s("fixture-audience")),
                    (
                        "present",
                        map(&[
                            ("files", map(&[("token", s("${id_token}"))])),
                            (
                                "env",
                                map(&[
                                    ("CLOUD_TOKEN_FILE", s("${file:token}")),
                                    ("CLOUD_ROLE", s("role:1/deployer")),
                                ]),
                            ),
                        ]),
                    ),
                ]),
                map(&[
                    ("kind", s("exec")),
                    (
                        "run",
                        list(vec![s("cloud"), s("configure"), s("export-credentials")]),
                    ),
                    ("present", map(&[("helper", s("cloud"))])),
                ]),
            ]),
        )]))
        .expect("parse");
        assert_eq!(def.sources.len(), 2);
        assert_eq!(def.sources[0].label(), "oidc");
        assert_eq!(def.sources[1].label(), "exec(cloud)");
        let laptop = def.presentation_for(&def.sources[1]).expect("presentation");
        assert_eq!(
            laptop.helper.as_ref().map(|h| h.presenter.as_str()),
            Some("cloud")
        );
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

    /// `persist` defaults to true, parses `False` and refuses a non-bool. It
    /// reaches no hash, because it only says where material is kept.
    #[tokio::test]
    async fn persist_defaults_on_and_reaches_no_hash() {
        use hplugin::driver::Driver as _;
        let base = || {
            vec![
                (
                    "sources",
                    list(vec![map(&[("kind", s("env")), ("names", s("TOKEN"))])]),
                ),
                ("present", map(&[("env", map(&[("T", s("${token}"))]))])),
            ]
        };
        let with = |persist: Option<Value>| {
            let mut config = base();
            config.extend(persist.map(|v| ("persist", v)));
            spec(&config)
        };
        assert!(parse_declaration(&with(None)).expect("parse").persist);
        assert!(
            parse_declaration(&with(Some(Value::Bool(true))))
                .expect("parse")
                .persist
        );
        assert!(
            !parse_declaration(&with(Some(Value::Bool(false))))
                .expect("parse")
                .persist
        );
        parse_declaration(&with(Some(s("no")))).expect_err("a string is not a bool");

        let ctoken = hcore::hasync::StdCancellationToken::new();
        let hash = async |persist: Option<Value>| {
            Driver
                .parse(
                    ParseRequest {
                        request_id: "r".to_string(),
                        target_spec: Arc::new(with(persist)),
                    },
                    &ctoken,
                )
                .await
                .expect("parse")
                .target_def
                .hash
        };
        let default = hash(None).await;
        assert_eq!(default, hash(Some(Value::Bool(false))).await);
        assert_eq!(default, hash(Some(Value::Bool(true))).await);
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
