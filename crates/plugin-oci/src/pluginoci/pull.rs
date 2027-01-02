//! The `oci_pull` driver: pulls an image from a registry into a cacheable
//! archive output.
//!
//! It is `http_fetch` for images: the bytes come from the network, not from
//! target inputs, and the pulled archive is a cacheable target output. So a base
//! image that many `docker_build` targets share is pulled once, and then served
//! from the local or remote cache.
//!
//! A pull needs `layout = True` to be such a base. It then writes an OCI layout
//! directory, which `docker_build`'s `bases` passes to buildx as
//! `--build-context <name>=oci-layout://…`, so the Dockerfile can `FROM <name>`.
//! Without it, the pulled archive can only be pushed or loaded. A plain
//! `FROM alpine:3.20` still goes to the network, unhashed, whatever this target
//! pulled.
//!
//! Two things decide what a pull returns, and both are in the cache key:
//!
//! - the **ref**. Like `http_fetch` without a `sha256`, a **mutable tag** is
//!   only as reproducible as the registry. heph keys on the ref string, so when
//!   the tag moves, the stale archive is still served. The driver warns; pin by
//!   `@sha256:` for reproducibility.
//! - the **platform**. A registry ref usually names a manifest *list*, and a
//!   pull selects instances out of it. An implicit choice would follow the host.
//!   Then an arm64 and an amd64 machine would share one cache entry for two
//!   different images, and macOS would ask for a `darwin` instance that no Linux
//!   image publishes. So the platform is always resolved to a concrete `os/arch`
//!   and always hashed.
//!
//!   `all_platforms = True` keeps the whole index instead of a selection. A base
//!   image for a **multi-platform** `docker_build` needs an instance for each of
//!   its platforms, and a one-instance layout has only one.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::htspec::{Spec, TargetSpecCache};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

use super::ws_path;

/// Config for an `oci_pull` target.
#[derive(Spec)]
struct OciPullSpec {
    /// Source image reference, e.g. `docker.io/library/alpine:3.20` or, pinned,
    /// `alpine@sha256:...`. Pin by digest for a reproducible pull.
    #[spec(required, rename = "ref")]
    src: String,
    /// Write an OCI **layout directory** instead of a single archive file. This
    /// is the form `docker_build`'s `bases` consumes: buildx's `oci-layout://`
    /// build context reads a layout tree, not a tar.
    layout: bool,
    /// Which platforms to pull out of a multi-platform manifest list, as
    /// `os/arch` (e.g. `["linux/amd64", "linux/arm64"]`). One entry takes one
    /// instance; several keep an index holding exactly those.
    ///
    /// Defaults to Linux on the host's architecture. It is always part of the
    /// cache key: otherwise an arm64 and an amd64 machine would share one entry
    /// for two different images. A platform the registry does not publish is an
    /// error that names the ones it does.
    ///
    /// Mutually exclusive with `all_platforms`.
    platforms: Vec<String>,
    /// Pull **every** instance of the manifest list instead of naming them,
    /// keeping the index intact.
    ///
    /// This is what a base image for a multi-platform `docker_build` needs: a
    /// single-instance layout has no manifest for the other platforms, so
    /// `platforms = ["linux/amd64", "linux/arm64"]` would fail on whichever one
    /// the base was not pulled for. Pair it with `layout = True`:
    ///
    /// ```python
    /// oci_pull(name = "alpine", ref = "alpine:3.20", layout = True, all_platforms = True)
    /// docker_build(name = "img", bases = {"base": ":alpine"},
    ///           platforms = ["linux/amd64", "linux/arm64"])
    /// ```
    ///
    all_platforms: bool,
    /// Output filename (or directory name, with `layout = True`), relative to
    /// the target's package. Must be a bare name. Default `<target name>.tar`,
    /// or `<target name>.oci` for a layout.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    out: Option<String>,
    /// Pull from an insecure (HTTP / self-signed) registry: plain HTTP, and
    /// certificate validation off.
    insecure: bool,
    /// Credentials to pull with, as `credential` target addresses presented
    /// with `heph.oci.docker([...])`. When set, the pull authenticates with
    /// these only, never with the host's own docker login, and a registry that
    /// none of them covers is an error. When empty, the pull is anonymous
    /// unless `ambient_credentials` is set.
    ///
    /// Not an input: nothing about a credential reaches the cache key. A tag
    /// resolves against the caller's identity, so two identities that pull one
    /// tag would share one cache entry. Pin by `@sha256:`, or set
    /// `cache = False`.
    credentials: Vec<String>,
    /// Pull with the host's own docker login (`~/.docker/config.json`, its
    /// `credsStore`/`credHelpers`, podman's `auth.json`). Off by default: a
    /// target that sets neither this nor `credentials` pulls anonymously.
    /// Not combinable with `credentials`, and subject to the same caveat about
    /// tags.
    ambient_credentials: bool,
    /// Caching for the pulled archive. Defaults to on for both tiers. A pull is
    /// content-addressed only when the ref is digest-pinned.
    cache: TargetSpecCache,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. IO-bound: an undeclared `cpu` costs 0.1. Never hashed.
    resources: hplugin::driver::Resources,
}

/// Which instance(s) of a manifest list a pull takes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum PlatformSelect {
    /// The platforms named in `platforms`, or the host's own when it is empty.
    /// Always concrete, never the client's default: on a mac that is a `darwin`
    /// instance, which no Linux image publishes.
    Only(Vec<String>),
    /// Every instance the registry has, index intact.
    All,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct OciPullDef {
    src: String,
    /// Workspace-relative output archive (or layout directory) path.
    out: String,
    layout: bool,
    /// Which instances of the manifest list are pulled. The host's own platform
    /// is written out here, so that the key holds it.
    platform: PlatformSelect,
    insecure: bool,
    /// Who the pull runs as, not what it pulls: deliberately not hashed.
    ambient_credentials: bool,
}

/// The first value in the def hash of an `oci_pull`. A new number changes the
/// cache key of every pull.
const OCI_PULL_FORMAT_VERSION: u32 = 4;

impl Hash for OciPullDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        OCI_PULL_FORMAT_VERSION.hash(state);
        self.src.hash(state);
        self.out.hash(state);
        self.layout.hash(state);
        match &self.platform {
            PlatformSelect::Only(platforms) => {
                "only".hash(state);
                platforms.hash(state);
            }
            PlatformSelect::All => "all".hash(state),
        }
        self.insecure.hash(state);
    }
}

/// True when `ref` is pinned to a content digest (`…@sha256:<64 hex>`), the only
/// form that makes the ref string a sound cache key.
///
/// A bare `@` is not enough: `alpine@latest` contains one and pins nothing.
fn is_digest_pinned(image_ref: &str) -> bool {
    let Some((_, digest)) = image_ref.rsplit_once('@') else {
        return false;
    };
    let Some((algo, hex)) = digest.split_once(':') else {
        return false;
    };
    !algo.is_empty() && hex.len() >= 32 && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// The parse-time warning for a `ref` that is not digest-pinned.
///
/// Parse asks no registry, so it cannot name the digest the tag points at. The
/// warning names a command that does: a forced run pulls, and the pull prints
/// the pinned ref ([`resolved_ref_warning`]). A cache hit never pulls, so
/// without `--force` that second warning would not appear.
fn unpinned_tag_warning(src: &str, addr: &str) -> String {
    // Quoted for a shell only when it needs it: an address with arguments can
    // carry a space in a value. A NUL byte cannot be quoted; print it as is.
    let addr = shlex::try_quote(addr).unwrap_or(std::borrow::Cow::Borrowed(addr));
    format!(
        "oci_pull: {src:?} is a mutable tag. heph caches on the ref string, so a moved tag \
         serves the stale archive. Pin `ref` to a digest: `heph run {addr} --force` pulls it \
         and prints the pinned ref"
    )
}

/// The run-time warning for a `ref` that is not digest-pinned: the digest it
/// resolved to, as the `ref = "…"` line to paste into the target.
fn resolved_ref_warning(src: &str, pinned_ref: &str) -> String {
    format!("oci_pull: {src:?} resolves to a digest. Pin it with: ref = \"{pinned_ref}\"")
}

/// Stateless: each pull builds its registry client from the target's own config.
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
            name: "pull".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        OciPullSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec = OciPullSpec::from(&req.target_spec.config).context("parse oci_pull config")?;
        let platform = match (spec.all_platforms, spec.platforms.is_empty()) {
            (true, false) => anyhow::bail!(
                "`all_platforms = True` pulls every instance, so `platforms` ({:?}) has nothing \
                 to select; drop one of them",
                spec.platforms
            ),
            (true, true) => PlatformSelect::All,
            // Normalized and validated at parse, so that a typo in the BUILD file
            // fails before anything runs.
            (false, true) => PlatformSelect::Only(vec![super::default_platform()]),
            (false, false) => PlatformSelect::Only(
                spec.platforms
                    .iter()
                    .map(|p| super::normalize_platform(p))
                    .collect::<anyhow::Result<Vec<_>>>()
                    .context("`platforms`")?,
            ),
        };

        let default_out = if spec.layout {
            format!("{}.oci", addr.name)
        } else {
            format!("{}.tar", addr.name)
        };
        let out_rel = spec.out.unwrap_or(default_out);
        anyhow::ensure!(
            std::path::Path::new(&out_rel)
                .file_name()
                .map(std::ffi::OsStr::new)
                == Some(out_rel.as_ref()),
            "`out` {out_rel:?} must be a bare name (no directory component): the driver writes it \
             into the target's package directory"
        );
        let out = ws_path(addr.package.as_str(), &out_rel);

        let cache: hplugin::driver::targetdef::CacheConfig = spec.cache.into();

        // An unpinned tag is allowed, with a warning: when the tag moves, the
        // cache key (the ref string) stays the same and the old image is
        // served. An `http_fetch` without a `sha256` has the same limit.
        if !is_digest_pinned(&spec.src) {
            tracing::warn!(
                image = spec.src,
                "{}",
                unpinned_tag_warning(&spec.src, &addr.format())
            );
            // With a credential, a tag also resolves against the caller's
            // identity. The key does not hold that identity, so a shared remote
            // entry serves one identity's image to another.
            if (!spec.credentials.is_empty() || spec.ambient_credentials) && cache.enabled {
                tracing::warn!(
                    image = spec.src,
                    "oci_pull: {:?} is pulled with credentials, so the tag resolves against \
                     whichever identity ran it, and the cache entry (remote included) is shared \
                     across identities; pin the ref by @sha256:digest, or set `cache = False`",
                    spec.src
                );
            }
        }

        super::auth::check_exclusive(&spec.credentials, spec.ambient_credentials)?;
        let credential_inputs =
            hdriver_support::credential::inputs(&spec.credentials, &addr.package)?;

        let def = OciPullDef {
            src: spec.src,
            out: out.clone(),
            layout: spec.layout,
            platform,
            insecure: spec.insecure,
            ambient_credentials: spec.ambient_credentials,
        };
        let hash = {
            let mut h =
                DebugHasher::new(Xxh3Default::new(), || format!("oci_pull_{}", addr.format()));
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                // The bytes come from the registry, not from other targets. The
                // edges here are the shared blob store and the credentials. They
                // materialize nothing and never reach this target's cache key.
                inputs: std::iter::once(super::platform::blobs_input())
                    .chain(credential_inputs)
                    .collect(),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutPath {
                        content: if spec.layout {
                            Content::DirPath(out)
                        } else {
                            Content::FilePath(out)
                        },
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                cache,
                hash,
                resources: spec
                    .resources
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::IO_CPU,
                    )
                    .context("oci.pull resources")?,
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
        let def = req.request.target.def_de::<OciPullDef>().clone();
        let out_name = std::path::Path::new(&def.out)
            .file_name()
            .with_context(|| format!("out {:?} has no file name", def.out))?;
        let out_path = req.sandbox_pkg_dir.join(out_name);

        // Blobs go into the shared store, so two images that share a base layer
        // download it once. Both directories below are outside the package dir,
        // so the blobs are never collected as an output.
        let blob_dir = match req
            .request
            .scratch
            .iter()
            .find(|m| m.env == super::platform::BLOBS_ENV)
        {
            Some(mount) => mount.dir.clone(),
            // An older host carries no scratch mounts on `RunRequest`. Use a
            // directory of this sandbox: to download a shared base layer again
            // is slow, never wrong.
            None => req.sandbox_dir.join("heph-oci-blobs"),
        };
        let creds = super::auth::RegistryCredentials::for_run(
            req.request.target,
            def.ambient_credentials,
            &req.request.credentials,
            &req.sandbox_dir,
            req.request.ca_bundle.as_deref(),
            ctoken,
        )?;
        let pull =
            super::registry::pull_layout(&def.src, &def.platform, def.insecure, &blob_dir, &creds);
        let pulled = super::registry::until_cancelled(pull, ctoken)
            .await?
            .map_err(|e| {
                let context = creds.failure_context(format!("pull image {}", def.src), &e);
                e.context(context)
            })?;
        let super::registry::Pulled {
            index,
            blobs,
            pinned_ref,
        } = pulled;

        // The parse-time warning can only say that the ref is mutable. Only the
        // registry knows the digest it points at, so this warning gives it. With
        // that digest in `ref`, the pull is reproducible.
        //
        // A cache hit resolves nothing, so it does not warn here.
        if !is_digest_pinned(&def.src) {
            tracing::warn!(
                image = def.src,
                resolved = pinned_ref,
                "{}",
                resolved_ref_warning(&def.src, &pinned_ref)
            );
        }

        if def.layout {
            // A layout *directory* is the shape `docker_build`'s `bases` consumes:
            // buildx's `oci-layout://` reads a tree, not a tar.
            super::archive::write_layout_dir_blobs(&out_path, &index, &blobs)
        } else {
            super::archive::write_layout_tar_blobs(&out_path, &index, &blobs)
        }
        .with_context(|| format!("write the pulled image to {out_path:?}"))?;

        Ok(ManagedRunResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn parse_req(addr: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr).expect("addr"),
                driver: "oci.pull".to_string(),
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

    /// A digest-pinned ref, 64 hex chars: the form `is_digest_pinned` accepts.
    const PINNED: &str =
        "alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Only a real content digest counts as a pin. `@latest` contains an `@`
    /// and pins nothing, so it must still warn.
    #[test]
    fn digest_pin_detection_requires_a_real_digest() {
        assert!(is_digest_pinned(PINNED));
        assert!(!is_digest_pinned("alpine@latest"));
        assert!(!is_digest_pinned("alpine:3.20"));
        assert!(!is_digest_pinned("alpine@sha256:nothex"));
    }

    /// A cache hit only shows the parse-time warning, which cannot know the
    /// digest: it gives a command to paste, which pulls and prints the pin.
    #[test]
    fn unpinned_warning_names_a_pasteable_command() {
        let msg = unpinned_tag_warning("alpine:3.20", "//base:alpine");
        assert!(
            msg.contains("`heph run //base:alpine --force`"),
            "no pasteable command: {msg}"
        );
        // An argument value with a space would split into two shell words.
        let msg = unpinned_tag_warning("alpine:3.20", "//base:alpine@v=a b");
        assert!(
            msg.contains("`heph run '//base:alpine@v=a b' --force`"),
            "address not shell-quoted: {msg}"
        );
    }

    /// A real pull of an unpinned ref prints the `ref = "…"` line itself, ready
    /// to paste into the target.
    #[test]
    fn resolved_warning_prints_the_ref_line_to_paste() {
        let pinned = "docker.io/library/alpine@sha256:0123456789abcdef";
        let msg = resolved_ref_warning("alpine:3.20", pinned);
        assert!(
            msg.ends_with(&format!("ref = \"{pinned}\"")),
            "no pasteable ref line: {msg}"
        );
    }

    #[tokio::test]
    async fn parse_declares_one_output_the_blob_store_and_is_cached() {
        let resp = parse(
            "//base:alpine",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        // The only edge is the shared blob store, and it must stay invisible to
        // the cache key: a pull returns the same image whether the store was warm
        // or empty.
        assert_eq!(resp.target_def.inputs.len(), 1);
        let blobs = &resp.target_def.inputs[0];
        assert_eq!(
            blobs.r#ref.r#ref.format(),
            super::super::platform::blobs_addr()
        );
        assert!(!blobs.hashed, "the blob store must not reach the cache key");
        assert!(!blobs.runtime, "the blob store materializes no artifacts");
        assert_eq!(resp.target_def.outputs.len(), 1);
        // Named for the target, so two pulls in one package do not collide.
        assert!(matches!(
            &resp.target_def.outputs[0].paths[0].content,
            Content::FilePath(p) if p == "base/alpine.tar"
        ));
        assert!(resp.target_def.cache.enabled);
        assert!(resp.target_def.cache.remote_enabled);
    }

    /// A credential is an edge that the cache key does not hold: annotated,
    /// neither hashed nor materialized. The def hash does not move, because the
    /// image does not depend on who pulls it.
    #[tokio::test]
    async fn credentials_are_unhashed_edges() {
        let without = parse(
            "//base:alpine",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        let with = parse(
            "//base:alpine",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                (
                    "credentials",
                    Value::List(vec![Value::String("//auth:hub".to_string())]),
                ),
            ]),
        )
        .await;

        let cred = with
            .target_def
            .inputs
            .iter()
            .find(|i| hdriver_support::credential::is_credential(&i.annotations))
            .expect("a credential edge");
        assert_eq!(cred.r#ref.r#ref.format(), "//auth:hub");
        assert!(!cred.hashed && !cred.runtime);
        assert_eq!(with.target_def.hash, without.target_def.hash);
    }

    /// The host's login says who pulls, not what, so the key does not move.
    /// Combined with `credentials` it is refused at parse.
    #[tokio::test]
    async fn ambient_credentials_is_unhashed_and_exclusive() {
        let without = parse(
            "//base:alpine",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        let mut ambient = cfg(&[
            ("ref", Value::String(PINNED.to_string())),
            ("ambient_credentials", Value::Bool(true)),
        ]);
        let with = parse("//base:alpine", ambient.clone()).await;
        assert_eq!(with.target_def.hash, without.target_def.hash);

        ambient.insert(
            "credentials".to_string(),
            Value::List(vec![Value::String("//auth:hub".to_string())]),
        );
        let err = Driver::new()
            .parse(
                parse_req("//base:alpine", ambient),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("both must be refused");
        assert!(format!("{err:#}").contains("exclusive"), "{err:#}");
    }

    /// The platform is part of the key: an arm64 host and an amd64 host must not
    /// share one cache entry for two different images.
    #[tokio::test]
    async fn parse_hash_differs_per_platform() {
        let a = parse(
            "//base:x",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                (
                    "platforms",
                    Value::List(vec![Value::String("linux/amd64".to_string())]),
                ),
            ]),
        )
        .await;
        let b = parse(
            "//base:x",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                (
                    "platforms",
                    Value::List(vec![Value::String("linux/arm64".to_string())]),
                ),
            ]),
        )
        .await;
        assert_ne!(
            a.target_def.hash, b.target_def.hash,
            "the pulled platform must be part of the cache key"
        );
    }

    /// A pull with no `platforms` records a concrete platform at parse, so the
    /// key holds it.
    #[tokio::test]
    async fn parse_defaults_platform_to_linux_host_arch() {
        let resp = parse(
            "//base:x",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        let def = resp.target_def.def::<OciPullDef>();
        let platform = super::super::default_platform();
        assert!(
            platform.starts_with("linux/"),
            "container images are linux images even on a mac host: {platform}"
        );
        assert_eq!(def.platform, PlatformSelect::Only(vec![platform]));
    }

    /// `layout = True` produces the OCI layout *directory* that `docker_build`'s
    /// `bases` (buildx `oci-layout://`) consumes. A tar cannot be used there.
    #[tokio::test]
    async fn parse_layout_declares_a_directory_output() {
        let resp = parse(
            "//base:alpine",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                ("layout", Value::Bool(true)),
            ]),
        )
        .await;
        assert!(matches!(
            &resp.target_def.outputs[0].paths[0].content,
            Content::DirPath(p) if p == "base/alpine.oci"
        ));
    }

    /// An all-platforms layout is what a `docker_build` with several `platforms`
    /// needs from its `bases` entry.
    #[tokio::test]
    async fn parse_all_platforms_selects_the_whole_index() {
        let resp = parse(
            "//base:alpine",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                ("layout", Value::Bool(true)),
                ("all_platforms", Value::Bool(true)),
            ]),
        )
        .await;
        assert_eq!(
            resp.target_def.def::<OciPullDef>().platform,
            PlatformSelect::All
        );
    }

    /// A one-instance archive and a full index are different bytes under the same
    /// ref, so they must not share a cache entry.
    #[tokio::test]
    async fn parse_hash_differs_between_all_platforms_and_one() {
        let one = parse(
            "//base:x",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        let all = parse(
            "//base:x",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                ("all_platforms", Value::Bool(true)),
            ]),
        )
        .await;
        assert_ne!(one.target_def.hash, all.target_def.hash);
    }

    /// The list of platforms is hashed as a list: no one name may stand for two
    /// others, or for the whole index.
    #[test]
    fn the_platforms_do_not_run_together_in_the_def_hash() {
        let only = |ps: &[&str]| PlatformSelect::Only(ps.iter().map(|p| p.to_string()).collect());
        let selects = [
            only(&["linux/amd64", "linux/arm64"]),
            only(&["linux/amd64,linux/arm64"]),
            only(&["all"]),
            PlatformSelect::All,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for platform in selects {
            let def = OciPullDef {
                src: PINNED.to_string(),
                out: "o.tar".to_string(),
                layout: false,
                platform: platform.clone(),
                insecure: false,
                ambient_credentials: false,
            };
            let mut h = Xxh3Default::new();
            def.hash(&mut h);
            assert!(seen.insert(h.finish()), "{platform:?}");
        }
    }

    /// `all_platforms` and `platforms` contradict each other. To follow either
    /// one silently would give an archive the BUILD file did not ask for.
    #[tokio::test]
    async fn parse_all_platforms_and_platform_are_exclusive() {
        let err = Driver::new()
            .parse(
                parse_req(
                    "//base:x",
                    cfg(&[
                        ("ref", Value::String(PINNED.to_string())),
                        ("all_platforms", Value::Bool(true)),
                        (
                            "platforms",
                            Value::List(vec![Value::String("linux/amd64".to_string())]),
                        ),
                    ]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("all_platforms + platform must fail");
        assert!(format!("{err:#}").contains("all_platforms"), "got: {err:#}");
    }

    /// `out` names a file in the package dir; a subdirectory would declare an
    /// output path that `run` never writes.
    #[tokio::test]
    async fn parse_rejects_out_with_a_directory_component() {
        let err = Driver::new()
            .parse(
                parse_req(
                    "//base:x",
                    cfg(&[
                        ("ref", Value::String(PINNED.to_string())),
                        ("out", Value::String("sub/image.tar".to_string())),
                    ]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("a nested `out` must fail");
        assert!(format!("{err:#}").contains("bare name"), "got: {err:#}");
    }

    #[tokio::test]
    async fn parse_requires_ref() {
        let err = Driver::new()
            .parse(
                parse_req("//base:x", cfg(&[])),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("missing ref must fail");
        assert!(format!("{err:#}").contains("ref"), "got: {err:#}");
    }

    /// Different refs are distinct cache entries.
    #[tokio::test]
    async fn parse_hash_differs_per_ref() {
        let a = parse(
            "//base:x",
            cfg(&[("ref", Value::String("a@sha256:1".to_string()))]),
        )
        .await;
        let b = parse(
            "//base:x",
            cfg(&[("ref", Value::String("b@sha256:2".to_string()))]),
        )
        .await;
        assert_ne!(a.target_def.hash, b.target_def.hash);
    }
}
