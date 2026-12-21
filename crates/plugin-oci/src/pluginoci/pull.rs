//! The `oci_pull` driver: pulls an image from a registry into a cacheable
//! archive output.
//!
//! The image-world analogue of `http_fetch`: bytes come from the network (no
//! target inputs), and the pulled archive is a cacheable target output — so a
//! base image shared by many `docker_build` builds is pulled once and served from
//! the local or remote cache thereafter.
//!
//! To actually *be* that shared base, a pull needs `layout = True`: that writes
//! an OCI layout directory, which `docker_build`'s `bases` wires to a buildx
//! `--build-context <name>=oci-layout://…` so the Dockerfile can `FROM <name>`.
//! Without it the pulled archive can only be pushed or loaded — a plain
//! `FROM alpine:3.20` still goes to the network, unhashed, whatever this target
//! pulled.
//!
//! Two things decide what a pull returns, and both are in the cache key:
//!
//! - the **ref**. Like `http_fetch` without a `sha256`, a **mutable tag** is
//!   only as reproducible as the registry: heph keys on the ref string, so if
//!   the tag later moves the stale archive is still served. The driver warns;
//!   pin by `@sha256:` for reproducibility.
//! - the **platform**. A registry ref usually names a manifest *list*, and both
//!   tools pick one instance out of it. Left implicit that choice follows the
//!   host — which would make an arm64 and an amd64 machine share one cache entry
//!   for two different images, and would fail outright on macOS, where skopeo
//!   would ask for a `darwin` instance no Linux image publishes. So the platform
//!   is always resolved to a concrete `os/arch` and always hashed.
//!
//!   `all_platforms = True` is the other half of that: it keeps the whole index
//!   rather than selecting one instance, which is what a base image for a
//!   **multi-platform** `docker_build` has to be — a one-instance layout has no
//!   manifest for the architectures it was not pulled for.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse,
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
    ///
    /// Deferrable: `${read://pkg:name}` is the contents of that target's single
    /// output (a lockfile entry, say), and the producer's content reaches the
    /// cache key. Not `${runtime_read://…}`: the ref selects what is pulled. A
    /// computed ref is checked for a digest pin when it is pulled, not at
    /// parse.
    #[spec(required, rename = "ref")]
    src: Deferred<String>,
    /// Write an OCI **layout directory** instead of a single archive file. This
    /// is the form `docker_build`'s `bases` consumes — buildx's `oci-layout://`
    /// build context reads a layout tree, not a tar.
    ///
    /// This is the shape `docker_build`'s `bases` consumes.
    layout: bool,
    /// Which platforms to pull out of a multi-platform manifest list, as
    /// `os/arch` (e.g. `["linux/amd64", "linux/arm64"]`). One entry takes one
    /// instance; several keep an index holding exactly those.
    ///
    /// Defaults to Linux on the host's architecture, and is always part of the
    /// cache key — otherwise an arm64 and an amd64 machine would share one entry
    /// for two different images. A platform the registry does not publish is an
    /// error naming what it does.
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
    /// with `heph.auth.docker([...])`. When set, the registry is authenticated
    /// with these only — never with the host's own docker login — and a
    /// registry none of them covers is an error. When empty, the host's docker
    /// config is used, as the docker CLI would.
    ///
    /// Not an input: nothing about a credential reaches the cache key. So a
    /// credential-gated pull is only as cacheable as its `ref` is
    /// content-addressed — a tag resolves against the caller's identity, and two
    /// identities behind one tag would share one entry. Pin by `@sha256:`, or
    /// set `cache = False`.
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
    /// Always concrete — never "whatever the client defaults to", which on a mac
    /// is a `darwin` no Linux image publishes.
    Only(Vec<String>),
    /// Every instance the registry has, index intact.
    All,
}

impl PlatformSelect {
    /// Stable label for hashing and for the `oci_pull: pulled` log line.
    fn label(&self) -> String {
        match self {
            PlatformSelect::Only(ps) => ps.join(","),
            PlatformSelect::All => "all".to_string(),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct OciPullDef {
    /// Unresolved: `Deferred` hashes and serializes as the text the BUILD file
    /// wrote, so a literal ref keeps the def hash it had as a `String`.
    src: Deferred<String>,
    /// Workspace-relative output archive (or layout directory) path.
    out: String,
    layout: bool,
    /// Which instance of the manifest list is pulled. Never "whatever the host
    /// is" — that is what makes the key honest.
    platform: PlatformSelect,
    insecure: bool,
    /// Who the pull runs as, not what it pulls: deliberately not hashed.
    ambient_credentials: bool,
}

/// v3: `all_platforms` pulls the whole index, so the platform selection is no
/// longer a single `os/arch` string.
/// v4: pulled in-process over the distribution protocol; `tool` and `format` are
/// gone, so neither is in the key any more.
const OCI_PULL_FORMAT_VERSION: u32 = 4;

impl Hash for OciPullDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        OCI_PULL_FORMAT_VERSION.hash(state);
        self.src.hash(state);
        self.out.hash(state);
        self.layout.hash(state);
        self.platform.label().hash(state);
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
/// Parse asks no registry, so it cannot name the digest the tag points at. It
/// names the command that finds out instead: a forced run pulls, and the pull
/// prints the pinned ref ([`resolved_ref_warning`]). A cache hit never pulls,
/// so without `--force` that second warning would not appear.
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
/// resolved to, and where to put it.
///
/// `raw` is `ref` as the BUILD file wrote it, `src` its value. A literal is
/// pinned in the target itself, as the `ref = "…"` line to paste. A computed
/// ref (`${read://…}`) cannot be: hard-coding it would throw the producer
/// away, so the pin goes into the target the reference reads.
fn resolved_ref_warning(raw: &str, src: &str, pinned_ref: &str) -> String {
    match hcore::template::first_deferred_ref(raw) {
        None => {
            format!("oci_pull: {src:?} resolves to a digest. Pin it with: ref = \"{pinned_ref}\"")
        }
        Some(r) => format!(
            "oci_pull: `ref` {raw:?} resolved to {src:?}, a mutable tag, which resolves to the \
             digest {pinned_ref:?}. Pin it where the ref is computed: make the target `{}` reads \
             produce the digest, so `ref` resolves to {pinned_ref:?}",
            r.raw
        ),
    }
}

/// The warning for an unpinned `ref` pulled with credentials into a cached
/// target: the tag resolves against whichever identity ran it, and the cache
/// key cannot see which identity that was, so a shared remote entry serves one
/// identity's image to another.
///
/// `raw` and `src` as for [`resolved_ref_warning`]: a literal is warned on at
/// parse, a computed ref only at run, once it has a value; the advice names
/// where the pin goes.
fn credentialed_cache_warning(raw: &str, src: &str) -> String {
    match hcore::template::first_deferred_ref(raw) {
        None => format!(
            "oci_pull: {src:?} is pulled with credentials, so the tag resolves against \
             whichever identity ran it, and the cache entry (remote included) is shared across \
             identities; pin the ref by @sha256:digest, or set `cache = False`"
        ),
        Some(r) => format!(
            "oci_pull: `ref` {raw:?} resolved to {src:?}, pulled with credentials, so the tag \
             resolves against whichever identity ran it, and the cache entry (remote included) \
             is shared across identities; pin it by @sha256:digest in the target `{}` reads, \
             or set `cache = False`",
            r.raw
        ),
    }
}

/// Stateless: the registry client is built per pull from the target's own
/// config, and there is no host binary left to point anywhere.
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
            // Normalized and validated now rather than at run time: a malformed
            // platform is a typo in the BUILD file, and parse is where the user
            // finds out.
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

        // Fail open, but warn: an unpinned tag makes the cache key (the ref
        // string) lie if the tag later moves — same tradeoff as an http_fetch
        // without sha256. A `@` alone is not enough; require a real digest so
        // `alpine@latest` (which is not a pin) still warns.
        //
        // A ref holding a `${read://…}` is known only at run, where the pull
        // warns on what it resolved to (`resolved_ref_warning`,
        // `credentialed_cache_warning`); and its producer's content is in the
        // key, so the key moves with the ref.
        let src_reads =
            hcore::template::check_field_kinds(&"ref", spec.src.raw(), &super::REF_KINDS)
                .with_context(|| addr.format())?;
        let src = spec.src.raw();
        if !src_reads && !is_digest_pinned(src) {
            tracing::warn!(image = src, "{}", unpinned_tag_warning(src, &addr.format()));
            // The second axis of the same defect: behind a credential, a tag
            // resolves against the caller's identity, and the key cannot see
            // which identity that was — so a shared remote entry serves one
            // identity's image to another.
            if (!spec.credentials.is_empty() || spec.ambient_credentials) && cache.enabled {
                tracing::warn!(image = src, "{}", credentialed_cache_warning(src, src));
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
                // The bytes come from the registry, not from other targets — the
                // one edge here is the shared blob store, which materializes
                // nothing and never reaches this target's cache key.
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

        // Blobs land in the shared store, so two images sharing a base layer
        // download it once rather than once per pull target. It lives outside the
        // package dir either way, so it is never collected as an output.
        let blob_dir = match req
            .request
            .scratch
            .iter()
            .find(|m| m.env == super::platform::BLOBS_ENV)
        {
            Some(mount) => mount.dir.clone(),
            // No mount: an older host that does not carry scratch mounts on
            // `RunRequest`. Fall back to the per-sandbox directory this used to
            // always use — re-downloading a shared base layer is slow, never
            // wrong.
            None => req.sandbox_dir.join("heph-oci-blobs"),
        };
        let creds = super::auth::RegistryCredentials::for_run(
            req.request.target,
            def.ambient_credentials,
            &req.request.credentials,
            &req.sandbox_dir,
            ctoken,
        )?;
        let raw = def.src.raw();
        let src = req.request.resolve(&def.src).context("resolve `ref`")?;
        let src = src.as_ref();
        // Named here rather than by the registry client, whose error for an
        // image called "" says nothing about which field or producer wrote it.
        anyhow::ensure!(
            !src.trim().is_empty(),
            "`ref` {raw:?} resolved to {src:?}, which names no image"
        );
        // Parse warned on a literal ref pulled with credentials into a shared
        // cache; a computed one has a value only now.
        if hcore::template::has_deferred_ref(raw)
            && !is_digest_pinned(src)
            && !matches!(creds, super::auth::RegistryCredentials::None)
            && req.request.target.cache.enabled
        {
            tracing::warn!(image = src, "{}", credentialed_cache_warning(raw, src));
        }
        let pulled =
            super::registry::pull_layout(src, &def.platform, def.insecure, &blob_dir, &creds)
                .await
                .map_err(|e| {
                    let context = creds.failure_context(format!("pull image {src}"), &e);
                    e.context(context)
                })?;
        let super::registry::Pulled {
            index,
            blobs,
            pinned_ref,
        } = pulled;

        // The parse-time warning can only say *that* the ref is mutable — the
        // digest it currently points at is not known until the registry has been
        // asked. This is that answer, and it is the whole remedy: paste it back
        // into `ref` (or, for a computed ref, into what its reference reads)
        // and the pull becomes reproducible.
        //
        // Only on a real pull, so it does not nag on a cache hit, where nothing
        // was resolved and the recorded bytes are whatever the tag meant last.
        if !is_digest_pinned(src) {
            tracing::warn!(
                image = src,
                resolved = pinned_ref,
                "{}",
                resolved_ref_warning(raw, src, &pinned_ref)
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

    /// A digest-pinned ref, 64 hex chars — the form `is_digest_pinned` accepts.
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
        let msg = resolved_ref_warning("alpine:3.20", "alpine:3.20", pinned);
        assert!(
            msg.ends_with(&format!("ref = \"{pinned}\"")),
            "no pasteable ref line: {msg}"
        );
    }

    /// A computed ref is pinned where it is computed: hard-coding the value
    /// into `ref` would throw the producer away, so the advice names the
    /// reference whose target produces it, and offers no `ref = "…"` line.
    #[test]
    fn resolved_warning_for_a_computed_ref_names_the_producer() {
        let pinned = "docker.io/library/alpine@sha256:0123456789abcdef";
        let raw = "alpine:${read://base:version}";
        let msg = resolved_ref_warning(raw, "alpine:3.20", pinned);
        assert!(
            msg.contains("the target `${read://base:version}` reads"),
            "producer not named: {msg}"
        );
        assert!(msg.contains("\"alpine:3.20\""), "value not named: {msg}");
        assert!(msg.contains(pinned), "digest not named: {msg}");
        assert!(!msg.contains("ref = \""), "advises hard-coding: {msg}");
    }

    /// The credentials-and-cache warning, for a literal ref at parse and for a
    /// computed one at run: both name the remedy, and the computed one says
    /// the pin goes into the producer.
    #[test]
    fn credentialed_cache_warning_names_where_to_pin() {
        let msg = credentialed_cache_warning("alpine:3.20", "alpine:3.20");
        assert!(
            msg.contains("pulled with credentials")
                && msg.contains("pin the ref by @sha256:digest, or set `cache = False`"),
            "{msg}"
        );
        let msg = credentialed_cache_warning("${read://base:ref}", "alpine:3.20");
        assert!(
            msg.contains("pulled with credentials")
                && msg.contains("`ref` \"${read://base:ref}\" resolved to \"alpine:3.20\"")
                && msg.contains("in the target `${read://base:ref}` reads, or set `cache = False`"),
            "{msg}"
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

    /// A credential is an edge the cache key cannot see: annotated, neither
    /// hashed nor materialized, and the def hash does not move — the same image
    /// is the same image whoever was allowed to fetch it.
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

    /// Opting in to the host's login is who pulls, not what: the key holds
    /// still. Combined with `credentials` it is refused at parse.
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

    /// An implicit pull records a concrete platform rather than leaving it to
    /// whatever the host happens to be at run time.
    #[tokio::test]
    async fn parse_defaults_platform_to_linux_host_arch() {
        let resp = parse(
            "//base:x",
            cfg(&[("ref", Value::String(PINNED.to_string()))]),
        )
        .await;
        let def = resp.target_def.def::<OciPullDef>();
        assert_eq!(
            def.platform,
            PlatformSelect::Only(vec![super::super::default_platform()])
        );
        assert!(
            def.platform.label().starts_with("linux/"),
            "container images are linux images even on a mac host: {}",
            def.platform.label()
        );
    }

    /// `layout = True` produces the OCI layout *directory* that `docker_build`'s
    /// `bases` (buildx `oci-layout://`) can consume — a tar cannot be used there.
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

    /// The multi-arch base recipe: an all-platforms layout, which is what a
    /// `platforms = [...]` build needs from its `bases` entry.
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
    /// ref — they must not share a cache entry.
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

    /// Asking for every instance *and* naming one is a contradiction; honouring
    /// either silently would hand back an archive the BUILD file did not ask for.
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

    /// A literal `ref` hashes as it did when it was a plain string: pinned at
    /// the commit before it became deferrable, so an upgrade moves no pull's
    /// key.
    #[tokio::test]
    async fn a_literal_ref_keeps_its_def_hash() {
        let resp = parse(
            "//base:alpine",
            cfg(&[
                ("ref", Value::String(PINNED.to_string())),
                (
                    "platforms",
                    Value::List(vec![Value::String("linux/amd64".to_string())]),
                ),
            ]),
        )
        .await;
        assert_eq!(
            String::from_utf8(resp.target_def.hash).expect("utf-8 hash"),
            LITERAL_REF_DEF_HASH
        );
    }

    /// Computed at 5e7708d51, before `ref` was deferrable.
    const LITERAL_REF_DEF_HASH: &str = "5f059f3141a76841";

    async fn parse_ref(src: &str) -> anyhow::Result<ParseResponse> {
        Driver::new()
            .parse(
                parse_req(
                    "//base:alpine",
                    cfg(&[("ref", Value::String(src.to_string()))]),
                ),
                &StdCancellationToken::new(),
            )
            .await
    }

    /// `ref` takes `${read://…}`, beside text, and its text moves the def
    /// hash; a runtime read, a sandbox path or anything else is refused,
    /// naming the field.
    #[tokio::test]
    async fn ref_takes_reads_and_refuses_anything_else() {
        let a = parse_ref("${read://infra:base}").await.expect("a read");
        let b = parse_ref("reg.io/${read://infra:repo}@sha256:00")
            .await
            .expect("a read beside text");
        assert_ne!(a.target_def.hash, b.target_def.hash);

        let err = format!(
            "{:#}",
            parse_ref("${runtime_read://infra:base}")
                .await
                .err()
                .expect("refused")
        );
        assert!(
            err.contains("`ref` holds `${runtime_read://infra:base}`")
                && err.contains("a label, never a selector"),
            "{err}"
        );
        for bad in ["${src://app:x}", "alpine:${TAG}", "alpine:${resource:cpu}"] {
            let err = format!("{:#}", parse_ref(bad).await.err().expect("refused"));
            assert!(
                err.contains("`ref` holds") && err.contains("//base:alpine"),
                "{bad}: {err}"
            );
        }
    }

    /// At run the pull asks the registry for the resolved ref, never for the
    /// reference text.
    #[tokio::test]
    async fn a_read_ref_is_resolved_at_run() {
        use crate::pluginoci::registry::testreg::{MockRegistry, oci_manifest};
        use crate::pluginoci::testfake::{Sandbox, run_request};
        let reg = MockRegistry::start(None);
        reg.put("acme/base", "1.0", &oci_manifest());
        let mut config = cfg(&[("ref", Value::String("${read://infra:base}".to_string()))]);
        config.insert("insecure".to_string(), Value::Bool(true));
        let def = parse("//base:alpine", config).await.target_def;
        let sbx = Sandbox::new("base");
        let rid = "req".to_string();
        let mut req = run_request(&rid, "hashin", &def, &sbx, &[]);
        req.request.deferred = std::collections::BTreeMap::from([(
            "${read://infra:base}".to_string(),
            hplugin::driver::DeferredValue::Ready(format!("{}/acme/base:1.0", reg.host())),
        )]);
        // The mock serves manifests, not blobs: the pull gets as far as the
        // config blob, which is past the point the ref was used.
        let _ = Driver::new().run(req, &StdCancellationToken::new()).await;
        assert!(
            reg.requests()
                .iter()
                .any(|r| r.contains("/v2/acme/base/manifests/1.0")),
            "{:?}",
            reg.requests()
        );
    }

    /// A computed ref that resolves to nothing fails naming the field and its
    /// text, before any registry is asked for an image called "".
    #[tokio::test]
    async fn a_read_ref_resolving_to_nothing_fails_naming_ref() {
        use crate::pluginoci::testfake::{Sandbox, run_request};
        let def = parse(
            "//base:alpine",
            cfg(&[("ref", Value::String("${read://infra:base}".to_string()))]),
        )
        .await
        .target_def;
        let sbx = Sandbox::new("base");
        let rid = "req".to_string();
        for value in ["", " \n"] {
            let mut req = run_request(&rid, "hashin", &def, &sbx, &[]);
            req.request.deferred = std::collections::BTreeMap::from([(
                "${read://infra:base}".to_string(),
                hplugin::driver::DeferredValue::Ready(value.to_string()),
            )]);
            let err = format!(
                "{:#}",
                Driver::new()
                    .run(req, &StdCancellationToken::new())
                    .await
                    .err()
                    .expect("an empty ref must fail")
            );
            assert!(
                err.contains(&format!(
                    "`ref` \"${{read://infra:base}}\" resolved to {value:?}"
                )),
                "{value:?}: {err}"
            );
        }
    }
}
