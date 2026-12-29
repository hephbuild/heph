//! The `oci_push` driver: pushes an image archive (produced by a `docker_build`
//! target) to a registry.
//!
//! An *action*, not an artifact: it has an external side effect (the upload) and
//! is therefore **not cached** — it runs every time it is requested.
//!
//! Its one output, `<name>.ref`, is the reference it pushed to, resolved and in
//! full — `registry/repository:tag`, with `latest` written out when `ref` gave
//! no tag: with `${image_hashout}` or `${read://…}` in `ref`, the BUILD file
//! does not say which tag that was, and a later target may want to deploy it.
//!
//! Speaks the OCI distribution protocol in-process (see [`super::registry`]):
//! no daemon, no skopeo, and blobs the registry already has are skipped. A
//! multi-platform archive pushes every instance plus the manifest list that ties
//! them together.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hartifactcontent::PathFilter;
use hcore::hasync::Cancellable;
use hcore::hasync::retry::Retry;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, RunInput, TargetAddr, inputartifact,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

use super::auth::RegistryCredentials;
use super::{archive::Layout, dep_single_file, ref_output, registry, write_ref};

/// The `origin_id` of the single image-archive dep input.
const IMAGE_ORIGIN: &str = "image";

/// Config for an `oci_push` target.
#[derive(Spec)]
struct OciPushSpec {
    /// Target address of the image to push — a `docker_build` target. Only its
    /// archive output (group `""`) is consumed.
    #[spec(required)]
    image: String,
    /// Destination registry reference, e.g. `registry.io/me/app:1.2`.
    ///
    /// Deferrable: `${read://pkg:name}` is the contents of that target's single
    /// output. `${image_hashout}` is the hashout of the `image` input, so
    /// `registry.io/me/app:${image_hashout}` gives every distinct image its own
    /// tag. That one costs the cache key nothing: `image` is already a hashed
    /// input, so the value cannot change without the key changing too.
    ///
    /// The hashout is heph's content hash of the archive, not the registry
    /// digest. Naming the image through a `group` gives the hashout of the
    /// group's image.
    ///
    /// `${image_hashout}` needs an image with `"key_on": "output"` in its
    /// `cache`, the default of most drivers. With `"inputs"`, heph goes by what
    /// the image is built from and not by its content, and the push fails.
    #[spec(required, rename = "ref")]
    dest: Deferred<String>,

    /// Push to an insecure (HTTP / self-signed) registry: plain HTTP, and
    /// certificate validation off.
    insecure: bool,
    /// Credentials to push with, as `credential` target addresses presented
    /// with `heph.oci.docker([...])`. When set, the registry is authenticated
    /// with these only — never with the host's own docker login — and a
    /// registry none of them covers is an error. When empty, the push is
    /// anonymous unless `ambient_credentials` is set.
    ///
    /// Not an input: nothing about a credential reaches the cache key.
    credentials: Vec<String>,
    /// Push with the host's own docker login (`~/.docker/config.json`, its
    /// `credsStore`/`credHelpers`, podman's `auth.json`). Off by default: a
    /// target that sets neither this nor `credentials` pushes anonymously.
    /// Not combinable with `credentials`.
    ambient_credentials: bool,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. IO-bound: an undeclared `cpu` costs 0.1. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct OciPushDef {
    /// Unresolved: `Deferred` hashes and serializes as the text the BUILD file
    /// wrote, so the def hash of a literal `ref` is what it was as a `String`.
    dest: Deferred<String>,
    insecure: bool,
    /// Who the push runs as, not what it pushes: deliberately not hashed.
    ambient_credentials: bool,
}

/// v2: pushed in-process over the distribution protocol; `tool` and `format` are
/// gone, so neither is in the key any more.
/// v3: the pushed reference is an output, `<name>.ref`.
const OCI_PUSH_FORMAT_VERSION: u32 = 3;

impl Hash for OciPushDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        OCI_PUSH_FORMAT_VERSION.hash(state);
        self.dest.hash(state);
        self.insecure.hash(state);
    }
}

/// The variable `ref` may name besides a deferred reference: the hashout of the
/// image being pushed.
const IMAGE_HASHOUT: &str = "image_hashout";

/// Refuse, at parse, any `${…}` in `ref` that nothing would substitute.
///
/// A typo such as `${hashout}` would otherwise reach the registry as part of the
/// tag, or fail at run with a reference-parse error naming neither the field nor
/// the variables it accepts.
fn check_ref_template(raw: &str) -> anyhow::Result<()> {
    for piece in hcore::template::parse(raw).context("parse `ref`")? {
        let hcore::template::Piece::Ref(r) = piece else {
            continue;
        };
        super::refuse_runtime_read("oci_push", "ref", &r)?;
        let known = match r.kind {
            None => r.arg == IMAGE_HASHOUT,
            // Resolved by the host before the driver runs. Only `read`: a
            // `${src://…}` is a sandbox path, which is never an image reference.
            kind => hcore::template::claims(kind, r.arg, &[hcore::template::READ_KIND]),
        };
        anyhow::ensure!(
            known,
            "`ref` holds `{}`, which is not something oci_push substitutes: use \
             `${{{IMAGE_HASHOUT}}}` for the image's hashout, or `${{read://pkg:name}}` for a \
             target's output",
            r.raw
        );
    }
    Ok(())
}

/// How many pieces of `s` are this driver's own: `${image_hashout}` and `$$`.
/// `None` when `s` holds any other reference — other than a `${read://…}` when
/// `reads` is set — or does not parse.
fn own_pieces(s: &str, reads: bool) -> Option<usize> {
    use hcore::template::Piece;
    let mut n = 0;
    for piece in hcore::template::parse(s).ok()? {
        match piece {
            Piece::Text(_) => {}
            Piece::Escape => n += 1,
            Piece::Ref(r) if r.kind.is_none() && r.arg == IMAGE_HASHOUT => n += 1,
            Piece::Ref(r)
                if reads
                    && hcore::template::claims(r.kind, r.arg, &[hcore::template::READ_KIND]) => {}
            Piece::Ref(_) => return None,
        }
    }
    Some(n)
}

/// `ref` with `${image_hashout}` replaced by the image's hashout.
///
/// `raw` is the text the BUILD file wrote and `resolved` is it after the host
/// substituted every `${read://…}`. The host reproduces `${image_hashout}` and
/// `$$` byte for byte, so `resolved` holds exactly as many of them as `raw`. Any
/// more, or any other `${`, came out of a producer's output, and is refused
/// rather than interpreted: substitution is single-pass, as everywhere else in
/// heph (`hcore::template`).
///
/// `hashout` is only asked for when `ref` uses it, so a literal `ref` never
/// depends on it.
fn render_ref(
    raw: &str,
    resolved: &str,
    hashout: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    let want = own_pieces(raw, true).context("`ref` was not checked at parse")?;
    anyhow::ensure!(
        own_pieces(resolved, false) == Some(want),
        "`ref` resolved to {resolved:?}: a `${{read://…}}` value in it contains `$`, which \
         an image reference cannot. Make the producer emit a plain reference"
    );
    if want == 0 {
        return Ok(resolved.to_string());
    }
    let hashout = hashout()?;
    hcore::template::render(resolved, |_| Ok(hashout.clone()))
}

/// Push a docker-format archive with the docker CLI: load it into the daemon,
/// tag the loaded image as `dest`, push, then drop the tag again.
///
/// The load is an unavoidable side effect of the docker path (the CLI can only
/// push from the daemon's store), but the *tag* is not: leaving it behind would
/// silently do `oci_load`'s job on an `oci_push` target, so it is removed once
/// the push has succeeded.
/// Stateless: the registry client is built per push from the target's own
/// config, and there is no host binary left to point anywhere.
pub struct Driver {
    retry: Retry,
}

impl Default for Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver {
    pub fn new() -> Self {
        Driver {
            retry: super::retry::REGISTRY,
        }
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "push".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        OciPushSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec = OciPushSpec::from(&req.target_spec.config).context("parse oci_push config")?;
        check_ref_template(spec.dest.raw())?;

        // Consume only the image archive (group ""), never the digest group.
        let mut image_ref = TargetAddr::parse(&spec.image, &addr.package)
            .with_context(|| format!("parse image ref {:?}", spec.image))?;
        super::pin_archive_group(&mut image_ref, &spec.image)?;
        super::auth::check_exclusive(&spec.credentials, spec.ambient_credentials)?;
        let credential_inputs =
            hdriver_support::credential::inputs(&spec.credentials, &addr.package)?;

        let def = OciPushDef {
            dest: spec.dest,
            insecure: spec.insecure,
            ambient_credentials: spec.ambient_credentials,
        };
        let hash = {
            let mut h =
                DebugHasher::new(Xxh3Default::new(), || format!("oci_push_{}", addr.format()));
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: std::iter::once(Input {
                    dep_name: String::new(),
                    r#ref: image_ref,
                    mode: InputMode::Standard,
                    origin: InputOrigin::Unspecified,
                    origin_id: IMAGE_ORIGIN.to_string(),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                })
                .chain(credential_inputs)
                .collect(),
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
                    .context("oci.push resources")?,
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
        let def = req.request.target.def_de::<OciPushDef>().clone();
        let path = dep_single_file(&req, IMAGE_ORIGIN)?;
        let dest = req
            .request
            .resolve(&def.dest)
            .context("resolve oci_push `ref`")?;
        let dest = render_ref(def.dest.raw(), &dest, || image_hashout(&req))
            .context("substitute oci_push `ref`")?;
        let layout =
            Layout::read(&path).with_context(|| format!("read the image to push from {path:?}"))?;

        let creds = RegistryCredentials::for_run(
            req.request.target,
            def.ambient_credentials,
            &req.request.credentials,
            &req.sandbox_dir,
            ctoken,
        )?;
        let digest =
            registry::push_layout(&layout, &dest, def.insecure, &creds, &self.retry, ctoken)
                .await
                .map_err(|e| {
                    let context = creds.failure_context(format!("push {dest}"), &e);
                    e.context(context)
                })?;
        tracing::debug!(target_addr = %req.request.target.addr.format(), reference = %dest, %digest, "pushed");

        write_ref(&req, &registry::full_ref(&dest)?).await?;

        Ok(ManagedRunResponse::default())
    }
}

/// The hashout of the image to push. An `image` that is a group can hand over
/// several artifacts; [`dep_single_file`] accepts them when they hold one file
/// between them, and the hashout is that of the artifact holding it.
fn image_hashout(req: &ManagedRunRequest<'_, '_>) -> anyhow::Result<String> {
    let artifacts: Vec<&RunInput> = req
        .inputs
        .iter()
        .map(|m| &m.input)
        .filter(|i| {
            i.origin_id == IMAGE_ORIGIN && matches!(i.artifact.r#type, inputartifact::Type::Dep)
        })
        .collect();
    let mut image = None;
    for i in &artifacts {
        if artifacts.len() == 1 || stages_a_file(i)? {
            image = Some(i);
            break;
        }
    }
    let image = image.context("the image dep handed over no file")?;
    let image_addr = &image.source_addr;
    image.hashout()?.with_context(|| {
        format!(
            "`ref` of {} uses `${{{IMAGE_HASHOUT}}}`, the hash of the content of the image \
             {image_addr}. heph can't give it: {image_addr} has `\"key_on\": \"inputs\"` in its \
             `cache` (written there, or its driver's default), so heph goes by what the image is \
             built from and would not notice other content. Set `\"key_on\": \"output\"` in the \
             `cache` of {image_addr}, or write `ref` without `${{{IMAGE_HASHOUT}}}`.",
            req.request.target.addr
        )
    })
}

/// Whether anything of `input`'s artifact passes its filters.
fn stages_a_file(input: &RunInput) -> anyhow::Result<bool> {
    let filters = PathFilter::new(&input.filters);
    let paths = input.artifact.content.entry_paths();
    let paths =
        paths.with_context(|| format!("list the files of {}", input.source_addr.format()))?;
    Ok(paths.iter().any(|p| filters.matches(p)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::InputHash;
    use hplugin::driver::targetdef::path::Content;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn parse_req(addr: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr).expect("addr"),
                driver: "oci.push".to_string(),
                config,
                ..Default::default()
            }),
        }
    }

    fn cfg(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    async fn parse(addr: &str, config: HashMap<String, Value>) -> ParseResponse {
        Driver::new()
            .parse(parse_req(addr, config), &StdCancellationToken::new())
            .await
            .expect("parse")
    }

    #[tokio::test]
    async fn parse_declares_tar_group_input_and_the_ref_output() {
        let resp = parse(
            "//app:push",
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("ref", Value::String("reg.io/app:1".to_string())),
            ]),
        )
        .await;

        assert_eq!(resp.target_def.inputs.len(), 1);
        // Pinned to the archive group "", not all groups.
        assert_eq!(resp.target_def.inputs[0].r#ref.output.as_deref(), Some(""));
        assert_eq!(resp.target_def.inputs[0].r#ref.r#ref.format(), "//app:img");
        // One output, in the default group: what `${read://app:push}` reads.
        let [out] = resp.target_def.outputs.as_slice() else {
            panic!("one output, got {}", resp.target_def.outputs.len());
        };
        assert_eq!(out.group, "");
        let [path] = out.paths.as_slice() else {
            panic!("one path, got {:?}", out.paths);
        };
        assert!(
            matches!(&path.content, Content::FilePath(p) if p == "app/push.ref"),
            "{:?}",
            path.content
        );
        // An action: never cached.
        assert!(!resp.target_def.cache.enabled);
        assert!(!resp.target_def.cache.remote_enabled);
    }

    /// A credential is an edge the cache key cannot see: annotated, neither
    /// hashed nor materialized, and the def hash does not move.
    #[tokio::test]
    async fn credentials_are_unhashed_edges() {
        let base = [
            ("image", Value::String(":img".to_string())),
            ("ref", Value::String("reg.io/app:1".to_string())),
        ];
        let without = parse("//app:push", cfg(&base)).await;
        let mut with_cfg = cfg(&base);
        with_cfg.insert(
            "credentials".to_string(),
            Value::List(vec![Value::String("//auth:reg".to_string())]),
        );
        let with = parse("//app:push", with_cfg).await;

        let cred = with
            .target_def
            .inputs
            .iter()
            .find(|i| hdriver_support::credential::is_credential(&i.annotations))
            .expect("a credential edge");
        assert_eq!(cred.r#ref.r#ref.format(), "//auth:reg");
        assert!(!cred.hashed && !cred.runtime);
        assert_eq!(with.target_def.hash, without.target_def.hash);
    }

    /// Opting in to the host's login is who pushes, not what: the key holds
    /// still. Combined with `credentials` it is refused at parse.
    #[tokio::test]
    async fn ambient_credentials_is_unhashed_and_exclusive() {
        let base = [
            ("image", Value::String(":img".to_string())),
            ("ref", Value::String("reg.io/app:1".to_string())),
        ];
        let without = parse("//app:push", cfg(&base)).await;
        let mut ambient = cfg(&base);
        ambient.insert("ambient_credentials".to_string(), Value::Bool(true));
        let with = parse("//app:push", ambient.clone()).await;
        assert_eq!(with.target_def.hash, without.target_def.hash);

        ambient.insert(
            "credentials".to_string(),
            Value::List(vec![Value::String("//auth:reg".to_string())]),
        );
        let err = Driver::new()
            .parse(
                parse_req("//app:push", ambient),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("both must be refused");
        assert!(format!("{err:#}").contains("exclusive"), "{err:#}");
    }

    /// `ref` is a `Deferred`, which is what makes the host accept a
    /// `${read://…}` in it rather than refusing it for the whole driver.
    #[test]
    fn the_driver_accepts_deferred_values() {
        assert!(Driver::new().schema().accepts_deferred);
    }

    /// Written out by hand: the version, the `ref` as its one part of text
    /// (their number, the tag, the length, the bytes) and `insecure`.
    #[test]
    fn the_hashed_bytes_of_a_literal_ref() {
        let def = |dest: Deferred<String>| OciPushDef {
            dest,
            insecure: false,
            ambient_credentials: false,
        };
        let hash = |d: &OciPushDef| {
            let mut h = Xxh3Default::new();
            d.hash(&mut h);
            h.finish()
        };
        let mut h = Xxh3Default::new();
        OCI_PUSH_FORMAT_VERSION.hash(&mut h);
        h.write(b"\x01\0\0\0\0\0\0\0\x00\x0c\0\0\0\0\0\0\0reg.io/app:1");
        false.hash(&mut h);
        assert_eq!(hash(&def(Deferred::new("reg.io/app:1"))), h.finish());
    }

    #[test]
    fn ref_template_accepts_what_is_substituted() {
        for ok in [
            "reg.io/app:1",
            "reg.io/app:${image_hashout}",
            "${read://infra:registry}/app:${image_hashout}",
            "${read://infra:ref}",
        ] {
            check_ref_template(ok).unwrap_or_else(|e| panic!("{ok:?}: {e:#}"));
        }
    }

    /// Each of these would otherwise reach the registry as text, or fail at run
    /// with an error that names neither the field nor what it accepts.
    #[test]
    fn ref_template_refuses_what_nothing_substitutes() {
        for bad in [
            "reg.io/app:${hashout}",
            "reg.io/app:${image_hashout2}",
            "reg.io/app:${IMAGE_HASHOUT}",
            "reg.io/app:${image_hashout }",
            "reg.io/app:${env:TAG}",
            // Not an absolute address, so the host leaves it alone.
            "reg.io/app:${read:tag}",
            "reg.io/app:${}",
            // A sandbox path is never an image reference.
            "${src://infra:x}/app:1",
        ] {
            let err = check_ref_template(bad).expect_err(bad);
            assert!(
                format!("{err:#}").contains("not something oci_push substitutes"),
                "{bad:?}: {err:#}"
            );
        }
        // Refused by the tokenizer, before the field check.
        for bad in [
            "reg.io/app:${image_hashout",
            "reg.io/app:${FOO:-${image_hashout}}",
        ] {
            check_ref_template(bad).expect_err(bad);
        }
    }

    fn hashout(v: &str) -> impl FnOnce() -> anyhow::Result<String> + '_ {
        move || Ok(v.to_string())
    }

    #[test]
    fn render_ref_substitutes_every_image_hashout() {
        let raw = "reg.io/app-${image_hashout}:${image_hashout}";
        assert_eq!(
            render_ref(raw, raw, hashout("abc")).expect("render"),
            "reg.io/app-abc:abc"
        );
        // A `${read://…}` the host resolved, next to ours.
        assert_eq!(
            render_ref(
                "${read://infra:repo}:${image_hashout}",
                "reg.io/app:${image_hashout}",
                hashout("abc")
            )
            .expect("render"),
            "reg.io/app:abc"
        );
    }

    /// A literal `ref` never asks for the hashout, so a push that worked before
    /// `${image_hashout}` existed cannot fail on it.
    #[test]
    fn render_ref_asks_for_the_hashout_only_when_used() {
        let never = || -> anyhow::Result<String> { panic!("hashout must not be read") };
        assert_eq!(
            render_ref("reg.io/app:1", "reg.io/app:1", never).expect("literal"),
            "reg.io/app:1"
        );
    }

    /// Pushes with `ref` an image that is no image, whose content has the hash
    /// `hashout` and of which the driver is told `hash`: how that ends.
    async fn push_told(r#ref: &str, hashout: &str, hash: InputHash) -> String {
        use super::super::testfake::{Sandbox, run_request};
        let sandbox = Sandbox::new("app");
        let config = cfg(&[
            ("image", Value::String(":img".to_string())),
            ("ref", Value::String(r#ref.to_string())),
        ]);
        let def = parse("//app:push", config).await.target_def;
        let archive = sandbox.dir.path().join("img.tar");
        std::fs::write(&archive, "no image").expect("write");
        let id = "r".to_string();
        let mut req = run_request(&id, "h", &def, &sandbox, &[(IMAGE_ORIGIN, vec![archive])]);
        let input = &mut req.inputs[0].input;
        input.source_addr = parse_addr("//app:img").expect("addr");
        input.hash = hash;
        input.artifact.content = Arc::new(hplugin::driver::outputartifact::OutputArtifact {
            group: String::new(),
            name: String::new(),
            r#type: hplugin::driver::outputartifact::Type::Output,
            content: hplugin::driver::outputartifact::Content::Raw(
                hplugin::driver::outputartifact::ContentRaw {
                    data: vec![],
                    path: "app/img.tar".to_string(),
                    x: false,
                },
            ),
            hashout: hashout.to_string(),
        });
        let pushed = Driver::new().run(req, &StdCancellationToken::new()).await;
        format!("{:#}", pushed.err().expect("it is no image"))
    }

    /// The key of the push holds no hash of such an image's content, so a tag
    /// made of it would be another one under the same key: refused before the
    /// image is even read, in-process and as a plugin is told of it.
    #[tokio::test]
    async fn an_image_keyed_on_its_inputs_has_no_hashout_to_push_with() {
        let message = "substitute oci_push `ref`: `ref` of //app:push uses `${image_hashout}`, \
            the hash of the content of the image //app:img. heph can't give it: //app:img has \
            `\"key_on\": \"inputs\"` in its `cache` (written there, or its driver's default), so \
            heph goes by what the image is built from and would not notice other content. Set \
            `\"key_on\": \"output\"` in the `cache` of //app:img, or write `ref` without \
            `${image_hashout}`.";
        for hash in [
            InputHash::KeyedOnInputs("hashin:1".into()),
            InputHash::NotSent,
        ] {
            let used = push_told("reg.io/app:v1-${image_hashout}", "abc", hash.clone()).await;
            assert_eq!(used, message);
            // One that doesn't use it gets as far as the image.
            let literal = push_told("reg.io/app:1", "abc", hash).await;
            assert!(literal.starts_with("read the image to push"), "{literal}");
        }
        let known = push_told("reg.io/app:${image_hashout}", "abc", InputHash::OfContent).await;
        assert!(known.starts_with("read the image to push"), "{known}");
    }

    /// `app:v1-${image_hashout}` with an empty hashout is `app:v1-`, a valid tag:
    /// a push to the wrong place rather than an error.
    #[tokio::test]
    async fn a_push_refuses_an_empty_hashout() {
        let unknown = push_told("reg.io/app:v1-${image_hashout}", "", InputHash::OfContent);
        assert_eq!(
            unknown.await,
            "substitute oci_push `ref`: the hash of the content of //app:img is not known"
        );
    }

    /// An `image` that hands over several artifacts, one of them holding the
    /// image, is tagged with that one's hashout wherever it is among them.
    #[test]
    fn image_hashout_is_of_the_artifact_that_holds_the_file() {
        use super::super::testfake::{Sandbox, run_request};
        use hplugin::driver::outputartifact::{self, OutputArtifact};
        let sandbox = Sandbox::new("app");
        let (id, def) = ("r".to_string(), TargetDef::default());
        let artifact = |hashout: &str| {
            Arc::new(OutputArtifact {
                group: String::new(),
                name: String::new(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                    data: vec![],
                    path: "app/img.tar".to_string(),
                    x: false,
                }),
                hashout: hashout.to_string(),
            })
        };
        for empty_first in [true, false] {
            let deps = [(IMAGE_ORIGIN, vec![]), (IMAGE_ORIGIN, vec![])];
            let mut req = run_request(&id, "h", &def, &sandbox, &deps);
            let (empty, image) = if empty_first { (0, 1) } else { (1, 0) };
            req.inputs[empty].input.artifact.content = artifact("empty");
            // Nothing in it matches, so it staged nothing.
            req.inputs[empty].input.filters = vec!["other".to_string()];
            req.inputs[image].input.artifact.content = artifact("image");
            assert_eq!(image_hashout(&req).expect("hashout"), "image");
        }
    }

    /// Substitution is single-pass:whatever a `${read://…}` producer emits is a
    /// value, never a template. Each of these came out of a producer.
    #[test]
    fn render_ref_never_interprets_a_producers_output() {
        let raw = "${read://infra:ref}";
        for resolved in [
            "reg.io/app:${image_hashout}",
            "reg.io/app:${tag}",
            "reg.io/a$$b:1",
            "reg.io/app:${",
        ] {
            let err = render_ref(raw, resolved, hashout("abc")).expect_err(resolved);
            assert!(
                format!("{err:#}").contains("contains `$`"),
                "{resolved:?}: {err:#}"
            );
        }
    }

    /// The check is wired into `parse`, not only defined: a typo is refused
    /// before anything runs.
    #[tokio::test]
    async fn parse_refuses_an_unknown_ref_variable() {
        let with_ref = |r: &str| {
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("ref", Value::String(r.to_string())),
            ])
        };
        let err = Driver::new()
            .parse(
                parse_req("//app:push", with_ref("reg.io/app:${hashout}")),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("a typo must be refused");
        assert!(format!("{err:#}").contains("${hashout}"), "{err:#}");

        parse(
            "//app:push",
            with_ref("${read://infra:r}/app:${image_hashout}"),
        )
        .await;
    }

    /// I3 / D16: `ref` selects where the image is pushed, so a
    /// `${runtime_read://…}`, kept out of the cache key, is refused at parse
    /// with a message naming it, not the generic "not something it
    /// substitutes".
    #[tokio::test]
    async fn runtime_read_allowed_or_refused_per_driver() {
        let with_ref = |r: &str| {
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("ref", Value::String(r.to_string())),
            ])
        };
        for bad in [
            "${runtime_read://infra:r}/app:${image_hashout}",
            "reg.io/app:${runtime_read://infra:v|grp}",
        ] {
            let err = Driver::new()
                .parse(
                    parse_req("//app:push", with_ref(bad)),
                    &StdCancellationToken::new(),
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{bad} must be refused"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("refuses `${runtime_read://…}`")
                    && msg.contains("a label, never a selector"),
                "{bad}: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn parse_requires_image_and_ref() {
        let err = Driver::new()
            .parse(
                parse_req(
                    "//app:push",
                    cfg(&[("ref", Value::String("x".to_string()))]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("missing image must fail");
        assert!(format!("{err:#}").contains("image"), "got: {err:#}");
    }

    /// Handing skopeo the `digest` group would give it a text file where it
    /// expects an archive, failing deep inside its layout parser.
    #[tokio::test]
    async fn parse_rejects_an_explicit_output_group() {
        let err = Driver::new()
            .parse(
                parse_req(
                    "//app:push",
                    cfg(&[
                        ("image", Value::String(":img|digest".to_string())),
                        ("ref", Value::String("r".to_string())),
                    ]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("an explicit group must fail");
        assert!(format!("{err:#}").contains("digest"), "got: {err:#}");
    }
}
