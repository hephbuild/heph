//! The `oci_tag` driver: points more tags at an image already in a registry.
//!
//! An *action* with an external side effect (moving tags), so it is **not
//! cached**: it runs every time it is requested.
//!
//! The image's manifest is fetched and pushed back, byte for byte, under each
//! new tag. Nothing is downloaded beyond the manifest and nothing is rebuilt,
//! and every tag resolves to the same digest as `ref` — including a
//! multi-platform list, which is retagged whole. A tag is added in the
//! repository `ref` names: the blobs are already there, and copying an image to
//! another repository is a push, not a tag.
//!
//! A tag that already exists is moved, silently; one that already points at
//! the image is not written at all, so a re-run costs the registry reads, not
//! writes. The tags are not moved atomically: each is its own `PUT`, so a
//! failure partway leaves the earlier ones moved. The error names them, and a
//! re-run moves the rest.
//!
//! A run the registry turns away for now (HTTP 429, any 5xx) fails retryable,
//! and the engine runs it again with a growing, jittered wait (`retry.rs`);
//! the tags an earlier attempt moved are not written again. To keep many tag
//! targets from tripping a registry's rate limit in the first place, give them
//! a custom `resources` pool (e.g. `registry_write`) and cap it in
//! `.hephconfig`.
//!
//! Its one output, `<name>.ref`, is the reference pinned to what the tags now
//! point at, `registry/repository@digest` — the digest, unlike `oci.push`'s
//! `registry/repository:tag`.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse,
};
use hplugin::htspec::Spec;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

use super::auth::RegistryCredentials;
use super::{ref_output, registry, write_ref};

/// Config for an `oci_tag` target.
#[derive(Spec)]
struct OciTagSpec {
    /// The image to tag, already in the registry, by tag or digest, e.g.
    /// `registry.io/me/app:sha-abc` or `registry.io/me/app@sha256:…`.
    ///
    /// Deferrable: `${read://pkg:name}` is the contents of that target's single
    /// output, so `ref = "${read://app:push}"` tags what an `oci.push` pushed.
    #[spec(required, rename = "ref")]
    reference: Deferred<String>,
    /// The tags to add, bare (`["1.2", "latest"]`), each in the repository
    /// `ref` names. A tag that already exists is moved to this image.
    ///
    /// Deferrable, each one: `"${read://pkg:name}"` is the contents of that
    /// target's single output (a version file, a computed `h1-<hash>`), and
    /// a tag may mix it with text (`"v${read://app:version}"`). A literal
    /// tag is checked at parse; one with a reference, once it is resolved,
    /// at run.
    #[spec(required)]
    tags: Vec<Deferred<String>>,
    /// Talk to an insecure (HTTP / self-signed) registry: plain HTTP, and
    /// certificate validation off.
    insecure: bool,
    /// Credentials to tag with, as `credential` target addresses presented
    /// with `heph.auth.docker([...])`. They need push access to the
    /// repository. When set, the registry is authenticated with these only —
    /// never with the host's own docker login — and a registry none of them
    /// covers is an error. When empty, the request is anonymous unless
    /// `ambient_credentials` is set.
    ///
    /// Not an input: nothing about a credential reaches the cache key.
    credentials: Vec<String>,
    /// Tag with the host's own docker login (`~/.docker/config.json`, its
    /// `credsStore`/`credHelpers`, podman's `auth.json`). Off by default: a
    /// target that sets neither this nor `credentials` is anonymous.
    /// Not combinable with `credentials`.
    ambient_credentials: bool,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. IO-bound: an undeclared `cpu` costs 0.1. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct OciTagDef {
    /// Unresolved: `Deferred` hashes and serializes as the text the BUILD file
    /// wrote.
    reference: Deferred<String>,
    /// Deduplicated by their text, in the order written; a literal one is
    /// checked. Unresolved, as `reference`: a def holding only literal tags
    /// hashes and serializes as it did when they were plain strings.
    tags: Vec<Deferred<String>>,
    insecure: bool,
    /// Not hashed: the target is never cached, and its output is a content
    /// address, the same digest whoever tagged. A `cache` option would need
    /// the identity in the key.
    ambient_credentials: bool,
}

const OCI_TAG_FORMAT_VERSION: u32 = 1;

impl Hash for OciTagDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        OCI_TAG_FORMAT_VERSION.hash(state);
        self.reference.hash(state);
        self.tags.hash(state);
        self.insecure.hash(state);
    }
}

/// The longest tag the distribution spec allows.
const MAX_TAG_LEN: usize = 128;

/// Refuse anything the distribution spec does not accept as a tag,
/// `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`: a literal tag at parse, one read from
/// a target's output once resolved, at run.
///
/// A whole reference is the likely mistake, and gets its own message: a tag
/// is added where the image already is, never in another repository.
fn check_tag(tag: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !tag.contains(['/', ':', '@']),
        "`tags` holds {tag:?}, which is a reference, not a tag: give the bare tag \
         (e.g. \"1.2\"). It is added in the repository `ref` names; copying an image to \
         another repository is an `oci.push`"
    );
    let valid = (1..=MAX_TAG_LEN).contains(&tag.len())
        && tag.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_alphanumeric() || b == b'_' || (i > 0 && (b == b'.' || b == b'-'))
        });
    anyhow::ensure!(
        valid,
        "`tags` holds {tag:?}, which is not a valid tag: up to {MAX_TAG_LEN} of letters, \
         digits, `_`, `.` and `-`, not starting with `.` or `-`"
    );
    Ok(())
}

/// `tags` as written, checked as far as parse can, with repeats of one text
/// dropped (first one wins). A literal tag is checked whole; one holding a
/// `${read://…}` only for references nothing would substitute, the rest at
/// run by [`resolved_tags`].
fn checked_tags(tags: Vec<Deferred<String>>) -> anyhow::Result<Vec<Deferred<String>>> {
    anyhow::ensure!(
        !tags.is_empty(),
        "`tags` is empty: name at least one tag to add"
    );
    let mut seen = std::collections::HashSet::with_capacity(tags.len());
    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        if !super::check_reads("oci_tag", "tags", tag.raw())? {
            check_tag(tag.raw())?;
        }
        if seen.insert(tag.raw().to_string()) {
            out.push(tag);
        }
    }
    Ok(out)
}

/// The def's tags resolved and checked, with repeats dropped (first one
/// wins): two references may read the same value.
fn resolved_tags(
    req: &hplugin::driver::RunRequest<'_, '_>,
    tags: &[Deferred<String>],
) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(tags.len());
    for tag in tags {
        let value = req
            .resolve(tag)
            .with_context(|| format!("resolve oci_tag `tags` entry {:?}", tag.raw()))?;
        check_tag(&value)
            .with_context(|| format!("`tags` entry {:?} resolved to {value:?}", tag.raw()))?;
        if !out.iter().any(|t| *t == value) {
            out.push(value.into_owned());
        }
    }
    Ok(out)
}

/// Stateless: the registry client is built per run from the target's config.
#[derive(Default)]
pub struct Driver;

impl Driver {
    pub fn new() -> Self {
        Driver
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "tag".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        OciTagSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec = OciTagSpec::from(&req.target_spec.config).context("parse oci_tag config")?;
        super::check_ref_reads("oci_tag", spec.reference.raw())?;
        let tags = checked_tags(spec.tags)?;
        super::auth::check_exclusive(&spec.credentials, spec.ambient_credentials)?;
        let inputs = hdriver_support::credential::inputs(&spec.credentials, &addr.package)?;

        let def = OciTagDef {
            reference: spec.reference,
            tags,
            insecure: spec.insecure,
            ambient_credentials: spec.ambient_credentials,
        };
        let hash = {
            let mut h =
                DebugHasher::new(Xxh3Default::new(), || format!("oci_tag_{}", addr.format()));
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs: vec![ref_output(addr)],
                // An action with an external side effect: never cached (the
                // default `CacheConfig::off()`), always runs.
                hash,
                resources: spec
                    .resources
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::IO_CPU,
                    )
                    .context("oci.tag resources")?,
                retry: Some(Arc::clone(&super::retry::DEFAULT)),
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
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<OciTagDef>().clone();
        let reference = req
            .request
            .resolve(&def.reference)
            .context("resolve oci_tag `ref`")?;
        let tags = resolved_tags(&req.request, &def.tags)?;
        let creds = RegistryCredentials::for_run(
            req.request.target,
            def.ambient_credentials,
            &req.request.credentials,
            &req.sandbox_dir,
            ctoken,
        )?;
        let pinned = registry::tag(&reference, &tags, def.insecure, &creds)
            .await
            .map_err(|e| {
                let what = format!("tag {reference} as {}", tags.join(", "));
                let context = creds.failure_context(what, &e);
                super::retry::mark(e.context(context))
            })?;
        tracing::debug!(target_addr = %req.request.target.addr.format(), %reference, ?tags, %pinned, "tagged");

        write_ref(&req, &pinned).await?;
        Ok(ManagedRunResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pluginoci::auth::tests::Presented;
    use crate::pluginoci::registry::testreg::{
        BEARER_TOKEN, BOT_ANSWER, BOT_BASIC, BOT_WRONG_ANSWER, MockRegistry, oci_manifest,
    };
    use crate::pluginoci::testfake::{Sandbox, run_request};
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::targetdef::path::Content;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn list(v: &[&str]) -> Value {
        Value::List(v.iter().map(|x| s(x)).collect())
    }

    async fn parse(config: &[(&str, Value)]) -> anyhow::Result<ParseResponse> {
        Driver::new()
            .parse(
                ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: Arc::new(TargetSpec {
                        addr: parse_addr("//app:tag").expect("addr"),
                        driver: "oci.tag".to_string(),
                        config: config
                            .iter()
                            .map(|(k, v)| ((*k).to_string(), v.clone()))
                            .collect::<HashMap<_, _>>(),
                        ..Default::default()
                    }),
                },
                &StdCancellationToken::new(),
            )
            .await
    }

    #[tokio::test]
    async fn parse_declares_only_the_ref_output_and_is_uncached() {
        let resp = parse(&[("ref", s("reg.io/app:1")), ("tags", list(&["latest"]))])
            .await
            .expect("parse");
        assert!(resp.target_def.inputs.is_empty());
        let [out] = resp.target_def.outputs.as_slice() else {
            panic!("one output, got {}", resp.target_def.outputs.len());
        };
        assert!(
            matches!(&out.paths[..], [p] if matches!(&p.content, Content::FilePath(f) if f == "app/tag.ref")),
            "{:?}",
            out.paths
        );
        assert!(!resp.target_def.cache.enabled);
        assert!(!resp.target_def.cache.remote_enabled);
        assert!(Driver::new().schema().accepts_deferred);
    }

    #[tokio::test]
    async fn credentials_are_unhashed_and_exclusive_with_ambient() {
        let base = [("ref", s("reg.io/app:1")), ("tags", list(&["latest"]))];
        let plain = parse(&base).await.expect("parse");
        let mut with = base.to_vec();
        with.push(("credentials", list(&["//auth:reg"])));
        let with = parse(&with).await.expect("parse");
        let [cred] = with.target_def.inputs.as_slice() else {
            panic!("one credential edge");
        };
        assert!(hdriver_support::credential::is_credential(
            &cred.annotations
        ));
        assert!(!cred.hashed && !cred.runtime);
        assert_eq!(with.target_def.hash, plain.target_def.hash);

        let mut both = base.to_vec();
        both.push(("credentials", list(&["//auth:reg"])));
        both.push(("ambient_credentials", Value::Bool(true)));
        let err = parse(&both).await.err().expect("both must be refused");
        assert!(format!("{err:#}").contains("exclusive"), "{err:#}");
    }

    #[test]
    fn tags_are_checked_against_the_spec_grammar() {
        let long = "a".repeat(MAX_TAG_LEN);
        for ok in ["latest", "1.2.3", "v1-rc_2", "_x", "A", long.as_str()] {
            check_tag(ok).unwrap_or_else(|e| panic!("{ok:?}: {e:#}"));
        }
        let too_long = "a".repeat(MAX_TAG_LEN + 1);
        for bad in [
            "",
            ".hidden",
            "-dash",
            "has space",
            "tab\t",
            "line\nbreak",
            "café",
            "a+b",
            too_long.as_str(),
        ] {
            let err = check_tag(bad).expect_err(bad);
            assert!(
                format!("{err:#}").contains("not a valid tag"),
                "{bad:?}: {err:#}"
            );
        }
        // A reference where a tag was wanted.
        for bad in ["reg.io/app:1", "app:1", "other/repo", "app@sha256:abc"] {
            let err = check_tag(bad).expect_err(bad);
            assert!(format!("{err:#}").contains("not a tag"), "{bad:?}: {err:#}");
        }
    }

    #[test]
    fn repeated_tags_are_dropped_and_none_is_refused() {
        let d = |t: &str| Deferred::<String>::new(t);
        assert_eq!(
            checked_tags(vec![d("b"), d("a"), d("b")]).expect("tags"),
            [d("b"), d("a")]
        );
        assert!(checked_tags(vec![]).is_err());
    }

    /// A tag may be read from a target's output, whole or inside text: a
    /// literal is checked at parse, one with a reference is not (its value
    /// is not known yet), and any `${…}` other than a read is refused,
    /// naming `tags`.
    #[tokio::test]
    async fn tags_take_reads_and_refuse_anything_else() {
        let resp = parse(&[
            ("ref", s("reg.io/app:1")),
            (
                "tags",
                list(&["${read://app:version}", "v${read://app:version}", "latest"]),
            ),
        ])
        .await
        .expect("reads are accepted");
        let def = resp.target_def.def_de::<OciTagDef>();
        assert_eq!(
            def.tags,
            [
                Deferred::new("${read://app:version}"),
                Deferred::new("v${read://app:version}"),
                Deferred::new("latest"),
            ]
        );
        // The read's text is not a tag; only a literal is held to the grammar.
        let err = parse(&[
            ("ref", s("reg.io/app:1")),
            ("tags", list(&["${read://app:version}", "bad tag"])),
        ])
        .await
        .err()
        .expect("a bad literal is refused");
        assert!(format!("{err:#}").contains("not a valid tag"), "{err:#}");
        for bad in ["${image_hashout}", "v$$1", "${resource:cpu}"] {
            let err = parse(&[("ref", s("reg.io/app:1")), ("tags", list(&[bad]))])
                .await
                .err()
                .unwrap_or_else(|| panic!("{bad:?} must be refused"));
            assert!(
                format!("{err:#}").contains("`tags` holds `")
                    && format!("{err:#}").contains("not something oci_tag substitutes"),
                "{bad:?}: {err:#}"
            );
        }
    }

    /// A tag that held only literals hashes as the plain string it was
    /// before `tags` was deferrable, so no def moves on upgrade; a read moves
    /// it by its text.
    #[tokio::test]
    async fn literal_tags_keep_their_def_hash() {
        let hash = |tags: &'static [&'static str]| async move {
            parse(&[("ref", s("reg.io/app:1")), ("tags", list(tags))])
                .await
                .expect("parse")
                .target_def
                .hash
        };
        let legacy = {
            let def = OciTagDef {
                reference: Deferred::new("reg.io/app:1"),
                tags: Vec::new(),
                insecure: false,
                ambient_credentials: false,
            };
            let mut h = DebugHasher::new(Xxh3Default::new(), || "oci_tag_//app:tag".to_string());
            OCI_TAG_FORMAT_VERSION.hash(&mut h);
            def.reference.hash(&mut h);
            vec!["1.2".to_string(), "latest".to_string()].hash(&mut h);
            def.insecure.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };
        assert_eq!(hash(&["1.2", "latest"]).await, legacy);
        assert_ne!(
            hash(&["${read://app:version}"]).await,
            hash(&["${read://app:other}"]).await
        );
    }

    /// The order and set of tags are what the target does, so they move the
    /// def hash; a repeat does not.
    #[tokio::test]
    async fn the_tags_reach_the_def_hash() {
        let hash = |tags: &'static [&'static str]| async move {
            parse(&[("ref", s("reg.io/app:1")), ("tags", list(tags))])
                .await
                .expect("parse")
                .target_def
                .hash
        };
        assert_ne!(hash(&["a"]).await, hash(&["b"]).await);
        assert_eq!(hash(&["a", "a"]).await, hash(&["a"]).await);
    }

    #[tokio::test]
    async fn parse_takes_reads_and_refuses_anything_else() {
        parse(&[("ref", s("${read://app:push}")), ("tags", list(&["1"]))])
            .await
            .expect("a read is accepted");
        let err = parse(&[
            ("ref", s("reg.io/app:${image_hashout}")),
            ("tags", list(&["1"])),
        ])
        .await
        .err()
        .expect("refused");
        assert!(
            format!("{err:#}").contains("not something oci_tag substitutes"),
            "{err:#}"
        );
    }

    /// I3 / D16: the reference and the tags select what the registry reads and
    /// writes, so a `${runtime_read://…}` in either is refused, named.
    #[tokio::test]
    async fn runtime_read_allowed_or_refused_per_driver() {
        for (field, cfg) in [
            (
                "ref",
                vec![
                    ("ref", s("${runtime_read://app:push}")),
                    ("tags", list(&["1"])),
                ],
            ),
            (
                "tags",
                vec![
                    ("ref", s("${read://app:push}")),
                    ("tags", list(&["${runtime_read://app:v}"])),
                ],
            ),
        ] {
            let err = parse(&cfg).await.err().expect("refused");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("`{field}` holds `${{runtime_read://"))
                    && msg.contains("a label, never a selector"),
                "{field}: {msg}"
            );
        }
    }

    async fn run(
        reference: &str,
        tags: &[&str],
        credentials: Vec<hplugin::driver::CredentialMount>,
    ) -> (Sandbox, anyhow::Result<ManagedRunResponse>) {
        run_with(reference, tags, credentials, &[]).await
    }

    /// [`run`], with `deferred` as the host's resolved values, keyed by the
    /// text each field holds.
    async fn run_with(
        reference: &str,
        tags: &[&str],
        credentials: Vec<hplugin::driver::CredentialMount>,
        deferred: &[(&str, &str)],
    ) -> (Sandbox, anyhow::Result<ManagedRunResponse>) {
        let creds: Vec<Value> = (0..credentials.len())
            .map(|i| s(&format!("//auth:c{i}")))
            .collect();
        let def = parse(&[
            ("ref", s(reference)),
            ("tags", list(tags)),
            ("insecure", Value::Bool(true)),
            ("credentials", Value::List(creds)),
        ])
        .await
        .expect("parse")
        .target_def;
        let sbx = Sandbox::new("app");
        let rid = "req".to_string();
        let mut req = run_request(&rid, "hashin", &def, &sbx, &[]);
        req.request.credentials = credentials;
        req.request.deferred = deferred
            .iter()
            .map(|(raw, v)| {
                (
                    (*raw).to_string(),
                    hplugin::driver::DeferredValue::Ready((*v).to_string()),
                )
            })
            .collect();
        let res = Driver::new().run(req, &StdCancellationToken::new()).await;
        (sbx, res)
    }

    /// The `METHOD path` of every manifest request `reg` received for `tag`.
    fn manifest_requests(reg: &MockRegistry, method: &str, tag: &str) -> usize {
        let line = format!("{method} /v2/acme/app/manifests/{tag}");
        reg.requests().iter().filter(|r| **r == line).count()
    }

    /// A tag read from a target's output is resolved at run and moved like a
    /// literal, beside a literal it resolves to the same value as; a value
    /// that is not a tag fails before anything is moved, naming the field's
    /// text.
    #[tokio::test]
    async fn a_read_tag_is_resolved_at_run() {
        let reg = MockRegistry::start(None);
        let digest = reg.put("acme/app", "build-1", &oci_manifest());
        let source = format!("{}/acme/app:build-1", reg.host());
        let (sbx, res) = run_with(
            &source,
            &["${read://app:hash}", "h1-${read://app:hash}", "abc"],
            vec![],
            &[
                ("${read://app:hash}", "abc"),
                ("h1-${read://app:hash}", "h1-abc"),
            ],
        )
        .await;
        res.expect("tag");
        for tag in ["abc", "h1-abc"] {
            let (_, bytes) = reg.get("acme/app", tag).expect(tag);
            assert_eq!(bytes, oci_manifest(), "{tag}");
        }
        let out = std::fs::read_to_string(sbx.pkg.join("tag.ref")).expect("output");
        assert_eq!(out, format!("{}/acme/app@{digest}", reg.host()));

        // A valid tag before the bad one: every tag is checked before any
        // moves, so `ok` is not written either.
        let (_sbx, res) = run_with(
            &source,
            &["ok", "${read://app:hash}"],
            vec![],
            &[("${read://app:hash}", "not/a:tag")],
        )
        .await;
        let msg = format!("{:#}", res.err().expect("refused"));
        assert!(
            msg.contains(r#"`tags` entry "${read://app:hash}" resolved to "not/a:tag""#)
                && msg.contains("not a tag"),
            "{msg}"
        );
        assert!(reg.get("acme/app", "ok").is_none());
    }

    /// Each tag gets the manifest's own bytes, so it resolves to the same
    /// digest; the output pins it.
    #[tokio::test]
    async fn every_tag_points_at_the_same_digest() {
        let reg = MockRegistry::start(None);
        let digest = reg.put("acme/app", "build-1", &oci_manifest());
        let (sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1.2", "latest"],
            vec![],
        )
        .await;
        res.expect("tag");
        for tag in ["1.2", "latest"] {
            let (_, bytes) = reg.get("acme/app", tag).expect(tag);
            assert_eq!(bytes, oci_manifest(), "{tag}");
        }
        let out = std::fs::read_to_string(sbx.pkg.join("tag.ref")).expect("output");
        assert_eq!(out, format!("{}/acme/app@{digest}", reg.host()));
    }

    /// The source is fetched before any tag is written: a source the registry
    /// does not have pushes nothing.
    #[tokio::test]
    async fn a_missing_source_tags_nothing() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        let (_sbx, res) = run(&format!("{}/acme/app:nope", reg.host()), &["1"], vec![]).await;
        let err = format!("{:#}", res.err().expect("missing"));
        assert!(err.contains("nothing to tag"), "{err}");
        assert!(
            !reg.requests().iter().any(|r| r.starts_with("PUT")),
            "{:?}",
            reg.requests()
        );
    }

    /// The declared credential reaches the registry on the push of the tag,
    /// and an anonymous attempt on the same registry writes nothing.
    #[tokio::test]
    async fn a_declared_credential_authenticates_the_tag() {
        let reg = MockRegistry::start(Some(BOT_BASIC));
        reg.put("acme/app", "build-1", &oci_manifest());
        let reference = format!("{}/acme/app:build-1", reg.host());

        let (_sbx, res) = run(&reference, &["1"], vec![]).await;
        let err = format!("{:#}", res.err().expect("anonymous is refused"));
        assert!(err.contains("anonymous"), "{err}");
        assert!(reg.get("acme/app", "1").is_none());

        let p = Presented::new("//auth:c0", &[&reg.host()], BOT_ANSWER);
        let (_sbx, res) = run(&reference, &["1"], vec![p.mount.clone()]).await;
        res.expect("authenticated tag");
        assert!(reg.get("acme/app", "1").is_some());
        assert!(
            reg.authorizations().iter().all(|a| a == BOT_BASIC),
            "only the declared identity is sent: {:?}",
            reg.authorizations()
        );
    }

    /// A Basic-challenge registry refusing the password fails the fetch of the
    /// source with a 401: an error, not "nothing to tag", and nothing written.
    #[tokio::test]
    async fn a_wrong_password_is_an_error_and_tags_nothing() {
        let reg = MockRegistry::start(Some(BOT_BASIC));
        reg.put("acme/app", "build-1", &oci_manifest());
        let p = Presented::new("//auth:c0", &[&reg.host()], BOT_WRONG_ANSWER);
        let (_sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1"],
            vec![p.mount.clone()],
        )
        .await;
        let err = format!("{:#}", res.err().expect("a wrong password is refused"));
        assert!(!err.contains("nothing to tag"), "{err}");
        assert!(
            err.contains("(authenticated with credential //auth:c0)"),
            "the refused credential is named: {err}"
        );
        assert!(
            !reg.requests().iter().any(|r| r.starts_with("PUT")),
            "{:?}",
            reg.requests()
        );
    }

    /// A registry behind the token flow: the credential goes, as Basic, to the
    /// token endpoint, for a pull and for a push scope, and every manifest
    /// request carries the token.
    #[tokio::test]
    async fn a_bearer_registry_exchanges_the_credential_for_pull_and_push() {
        let reg = MockRegistry::start_bearer(BOT_BASIC);
        reg.put("acme/app", "build-1", &oci_manifest());
        let p = Presented::new("//auth:c0", &[&reg.host()], BOT_ANSWER);
        let (_sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1"],
            vec![p.mount.clone()],
        )
        .await;
        res.expect("authenticated tag");
        assert_eq!(
            reg.get("acme/app", "1").map(|(_, b)| b),
            Some(oci_manifest())
        );

        let log = reg.log();
        assert!(
            log.iter().any(|r| r.line.starts_with("GET /token?")
                && r.authorization.as_deref() == Some(BOT_BASIC)),
            "{log:?}"
        );
        let bearer = format!("Bearer {BEARER_TOKEN}");
        let manifests: Vec<_> = log
            .iter()
            .filter(|r| r.line.contains("/manifests/"))
            .collect();
        assert!(
            manifests.iter().any(|r| r.line.starts_with("PUT")),
            "{log:?}"
        );
        assert!(
            manifests
                .iter()
                .all(|r| r.authorization.as_deref() == Some(bearer.as_str())),
            "{log:?}"
        );
        let scopes = reg.scopes();
        assert!(
            scopes.iter().any(|s| s == "repository:acme/app:pull"),
            "{scopes:?}"
        );
        assert!(
            scopes.iter().any(|s| s == "repository:acme/app:pull,push"),
            "{scopes:?}"
        );
    }

    /// A token endpoint refusing the credential is an error naming the
    /// registry, before any manifest request: neither a fall back to an
    /// anonymous fetch (which this registry answers with a 404, "nothing to
    /// tag") nor a write.
    #[tokio::test]
    async fn a_refused_token_exchange_is_an_error_and_touches_no_manifest() {
        let reg = MockRegistry::start_bearer(BOT_BASIC);
        reg.put("acme/app", "build-1", &oci_manifest());
        let p = Presented::new("//auth:c0", &[&reg.host()], BOT_WRONG_ANSWER);
        let (_sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1"],
            vec![p.mount.clone()],
        )
        .await;
        let err = format!("{:#}", res.err().expect("a refused exchange fails"));
        assert!(
            err.contains(&format!("authenticate to {}", reg.host())),
            "{err}"
        );
        assert!(!err.contains("nothing to tag"), "{err}");
        assert!(
            !reg.requests().iter().any(|r| r.contains("/manifests/")),
            "{:?}",
            reg.requests()
        );
    }

    /// A tag that already points elsewhere is moved to the source.
    #[tokio::test]
    async fn an_existing_tag_is_moved() {
        let reg = MockRegistry::start(None);
        let digest = reg.put("acme/app", "build-2", &oci_manifest());
        let old = br#"{"schemaVersion":2,"manifests":[]}"#;
        reg.put("acme/app", "1.2", old);
        let (_sbx, res) = run(
            &format!("{}/acme/app:build-2", reg.host()),
            &["1.2"],
            vec![],
        )
        .await;
        res.expect("tag");
        let (_, bytes) = reg.get("acme/app", "1.2").expect("1.2");
        assert_eq!(bytes, oci_manifest());
        assert_eq!(
            crate::pluginoci::registry::testreg::digest_of(&bytes),
            digest
        );
    }

    /// A `PUT` the registry refuses partway names the tag it failed on and the
    /// ones already moved, and stops there.
    #[tokio::test]
    async fn a_refused_tag_names_the_tags_already_moved() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        reg.make_immutable("acme/app", "latest");
        let (_sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1.2", "latest", "2"],
            vec![],
        )
        .await;
        let err = format!("{:#}", res.err().expect("the immutable tag is refused"));
        assert!(err.contains("move tag latest to sha256:"), "{err}");
        assert!(
            err.contains("(already moved: 1.2; a re-run moves the rest)"),
            "{err}"
        );
        assert!(reg.get("acme/app", "1.2").is_some());
        assert!(reg.get("acme/app", "2").is_none(), "stops at the failure");
        // A refusal is final: it is not retried.
        assert_eq!(manifest_requests(&reg, "PUT", "latest"), 1);
    }

    /// The first tag failing says so without a list of tags that moved, since
    /// none did.
    #[tokio::test]
    async fn a_first_tag_failing_names_no_moved_tags() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        reg.make_immutable("acme/app", "1");
        let (_sbx, res) = run(&format!("{}/acme/app:build-1", reg.host()), &["1"], vec![]).await;
        let err = format!("{:#}", res.err().expect("refused"));
        assert!(err.contains("move tag 1 to sha256:"), "{err}");
        assert!(!err.contains("already moved"), "{err}");
    }

    /// A tag that already points at the image is not written: `oci_tag` runs
    /// every time, and the write is what a registry meters hardest (ECR's
    /// `PutImage`). A tag pointing elsewhere still is.
    #[tokio::test]
    async fn a_tag_already_at_the_image_is_not_written() {
        let reg = MockRegistry::start(None);
        let digest = reg.put("acme/app", "build-1", &oci_manifest());
        reg.put("acme/app", "1.2", &oci_manifest());
        reg.put("acme/app", "old", br#"{"schemaVersion":2,"manifests":[]}"#);
        let (sbx, res) = run(
            &format!("{}/acme/app:build-1", reg.host()),
            &["1.2", "old", "new"],
            vec![],
        )
        .await;
        res.expect("tag");
        assert_eq!(
            manifest_requests(&reg, "PUT", "1.2"),
            0,
            "{:?}",
            reg.requests()
        );
        assert_eq!(manifest_requests(&reg, "PUT", "old"), 1);
        assert_eq!(manifest_requests(&reg, "PUT", "new"), 1);
        for tag in ["1.2", "old", "new"] {
            let (_, bytes) = reg.get("acme/app", tag).expect(tag);
            assert_eq!(
                crate::pluginoci::registry::testreg::digest_of(&bytes),
                digest
            );
        }
        // The output is the same pinned ref whether or not anything was written.
        let out = std::fs::read_to_string(sbx.pkg.join("tag.ref")).expect("ref");
        assert_eq!(out, format!("{}/acme/app@{digest}", reg.host()));
    }

    /// A write the registry rate-limits, or answers with a 5xx, fails the run
    /// once, with no retry of the driver's own, marked retryable; the
    /// engine's next attempt runs it again and it lands.
    #[tokio::test]
    async fn a_write_turned_away_for_now_fails_retryable_and_a_rerun_lands() {
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            let detail = status;
            let reg = MockRegistry::start(None);
            let digest = reg.put("acme/app", "build-1", &oci_manifest());
            reg.turn_away_puts(&[status]);
            let source = format!("{}/acme/app:build-1", reg.host());
            let (_sbx, res) = run(&source, &["1"], vec![]).await;
            let err = res.err().expect("turned away");
            let mark = hplugin::error::retryable(&err).unwrap_or_else(|| panic!("{err:#}"));
            assert_eq!(mark.kind, hplugin::error::RetryableKind::HttpStatus);
            assert_eq!(mark.detail, detail, "{status}");
            assert_eq!(manifest_requests(&reg, "PUT", "1"), 1, "{status}");

            let (_sbx, res) = run(&source, &["1"], vec![]).await;
            res.unwrap_or_else(|e| panic!("{status}: {e:#}"));
            assert_eq!(manifest_requests(&reg, "PUT", "1"), 2, "{status}");
            let (_, bytes) = reg.get("acme/app", "1").expect("1");
            assert_eq!(
                crate::pluginoci::registry::testreg::digest_of(&bytes),
                digest
            );
        }
    }

    /// The engine's retry re-runs the whole target, and a tag an earlier run
    /// already moved is checked, not written again: a retried run costs the
    /// registry no repeated writes.
    #[tokio::test]
    async fn a_rerun_writes_only_the_tags_not_yet_moved() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        let source = format!("{}/acme/app:build-1", reg.host());
        let (_sbx, res) = run(&source, &["1"], vec![]).await;
        res.expect("1 moves");

        // `1` already points at the image; the write of `2` is turned away.
        reg.turn_away_puts(&["503 Service Unavailable"]);
        let (_sbx, res) = run(&source, &["1", "2"], vec![]).await;
        let err = res.err().expect("2 turned away");
        assert!(hplugin::error::retryable(&err).is_some(), "{err:#}");
        let (_sbx, res) = run(&source, &["1", "2"], vec![]).await;
        res.expect("re-run");
        assert_eq!(
            manifest_requests(&reg, "PUT", "1"),
            1,
            "{:?}",
            reg.requests()
        );
        assert_eq!(
            manifest_requests(&reg, "PUT", "2"),
            2,
            "{:?}",
            reg.requests()
        );
    }

    /// A rate-limited write: the error leads with the rate limit and its
    /// remedy, before the registry's raw answer, and the write was sent once.
    #[tokio::test]
    async fn a_rate_limited_write_says_so_first() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        reg.turn_away_puts(&["429 Too Many Requests"; 10]);
        let (_sbx, res) = run(&format!("{}/acme/app:build-1", reg.host()), &["1"], vec![]).await;
        let err = format!("{:#}", res.err().expect("rate-limited"));
        assert_eq!(manifest_requests(&reg, "PUT", "1"), 1);
        let limited = err
            .find(crate::pluginoci::retry::RATE_LIMITED)
            .unwrap_or_else(|| panic!("{err}"));
        let raw = err.find("Rate exceeded").unwrap_or_else(|| panic!("{err}"));
        assert!(
            limited < raw,
            "the cause comes before the raw answer: {err}"
        );
        assert!(err.contains("`resources` pool"), "{err}");
        assert!(err.contains("move tag 1 to sha256:"), "{err}");
        assert!(!err.contains("already moved"), "{err}");
    }

    /// A 500 is retryable now (D1 widens #788's 429/502–504 to every 5xx):
    /// the run fails once, marked, and the engine's policy decides.
    #[tokio::test]
    async fn a_500_is_now_retryable() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        reg.turn_away_puts(&["500 Internal Server Error"]);
        let (_sbx, res) = run(&format!("{}/acme/app:build-1", reg.host()), &["1"], vec![]).await;
        let err = res.err().expect("500 fails");
        assert_eq!(manifest_requests(&reg, "PUT", "1"), 1, "{err:#}");
        let mark = hplugin::error::retryable(&err).unwrap_or_else(|| panic!("{err:#}"));
        assert_eq!(mark.detail, "500 Internal Server Error");
    }

    /// A refused write (an immutable tag answers 4xx) is final: unmarked.
    #[tokio::test]
    async fn a_refused_write_is_not_retryable() {
        let reg = MockRegistry::start(None);
        reg.put("acme/app", "build-1", &oci_manifest());
        reg.make_immutable("acme/app", "1");
        let (_sbx, res) = run(&format!("{}/acme/app:build-1", reg.host()), &["1"], vec![]).await;
        let err = res.err().expect("refused");
        assert!(hplugin::error::retryable(&err).is_none(), "{err:#}");
    }

    /// The driver advertises the registry default, one `Arc` for every
    /// target (D1).
    #[tokio::test]
    async fn the_def_advertises_the_registry_retry_default() {
        let def = parse(&[("ref", s("reg.io/app:1")), ("tags", list(&["latest"]))])
            .await
            .expect("parse")
            .target_def;
        let advertised = def.retry.expect("a default");
        assert!(Arc::ptr_eq(&advertised, &crate::pluginoci::retry::DEFAULT));
        assert_eq!(advertised.max_retries, Some(5));
        assert_eq!(advertised.backoff.initial_ms, Some(500));
        assert_eq!(advertised.backoff.max_ms, Some(8_000));
    }

    /// A custom pool, e.g. one that caps registry writes across tag targets,
    /// reaches the def as declared, and the IO default for `cpu` still
    /// applies beside it.
    #[tokio::test]
    async fn a_custom_resource_pool_reaches_the_def() {
        let resp = parse(&[
            ("ref", s("reg.io/app:1")),
            ("tags", list(&["latest"])),
            (
                "resources",
                Value::Map([("registry_write".to_owned(), Value::Int(1))].into()),
            ),
        ])
        .await
        .expect("parse");
        let resources = &resp.target_def.resources;
        assert_eq!(resources.declared("registry_write"), Some("1"));
        assert_eq!(
            resources.declared("cpu"),
            Some(hplugin::driver::Resources::IO_CPU)
        );
    }

    /// The target is never cached, which is what keeps the identity off its
    /// hash safe (see `OciTagDef::ambient_credentials`): `cache` is no option.
    #[tokio::test]
    async fn cache_is_refused() {
        let err = parse(&[
            ("ref", s("reg.io/app:1")),
            ("tags", list(&["latest"])),
            ("cache", Value::Bool(true)),
        ])
        .await
        .err()
        .expect("cache = True must be refused");
        assert!(format!("{err:#}").contains("cache"), "{err:#}");
    }
}
