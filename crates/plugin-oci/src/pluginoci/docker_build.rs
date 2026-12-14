//! The `docker_build` driver: builds a container image archive from a Dockerfile
//! and a build context, with `docker buildx`, into a cacheable target output.
//!
//! Named for what it needs, not for what it makes: it requires a running docker
//! daemon and a buildx builder, it can `RUN` arbitrary commands, and it is not
//! fully hermetic — see "What is NOT an input" below for the list of things that
//! change the image without changing the cache key.
//!
//! One target = one built image, materialized as a single archive file (`oci` or
//! `docker` format) plus a `digest` output group carrying the image digest as
//! plain text, so a downstream target (a deploy manifest, a compose file, an
//! `exec` target that records what was built) can read it without unpacking the
//! archive. `oci_push` / `oci_load` deliberately do *not* read it — they consume
//! the archive group — so the digest group exists for the graph, not for them.
//!
//! Caching is layered:
//!  1. **heph input-hash cache** (the big win): the build context files,
//!     Dockerfile, build args, build stage, platforms and base-image contexts
//!     are the target's inputs — an unchanged context is a cache hit and the
//!     image is *not* rebuilt, the archive is served from the local or remote
//!     cache. Image nondeterminism (timestamps) does not defeat this: heph keys
//!     on inputs and serves the identical cached archive to consumers.
//!  2. **BuildKit layer cache** when a build does run: `cache_from` / `cache_to`
//!     wire `docker buildx --cache-from/--cache-to` (registry or inline refs).
//!     These select where layers may be *reused from*; they change how long a
//!     build takes, and can change the exported layer digests, but never what
//!     the image does — so they are deliberately excluded from the input hash,
//!     and on a heph cache hit no build runs and they have no effect at all.
//!
//! # What is NOT an input
//!
//! The list above is not exhaustive over everything that can change the image.
//! These are known, deliberate exemptions — the same class as `http_fetch`
//! without a `sha256` — and each one means two machines can compute the same
//! cache key for different bytes:
//!
//! - **`FROM` base images.** BuildKit resolves them itself, from the network,
//!   against its own content store. `FROM alpine:3.20` is whatever that tag
//!   pointed at when the machine that populated the cache last resolved it.
//!   Pin `FROM` by `@sha256:`, or produce the base with an `oci_pull` target and
//!   reference it through `bases`, which *is* a hashed input.
//! - **Anything `RUN` fetches** — `apt-get`, `curl`, `npm ci`. Execution-time
//!   downloads are neither content-addressed nor verified.
//! - **Secret and SSH *values*.** The spec strings are hashed; what the agent or
//!   the environment hands the build is not, and cannot be (it would land in the
//!   `HEPH_DEBUG_HASH` trace).
//! - **The host `docker` / `buildx` version.** BuildKit changes
//!   output-visible defaults across releases (attestations, compression), so two
//!   machines on different versions can produce structurally different archives
//!   under one key. Pinning the toolchain is the end state; the host is what
//!   ships today.
//! - **`.dockerignore`.** Nothing stages one, so unless a `context` target
//!   produces it the build sees none — a heph-built image can therefore differ
//!   from the same `docker build` run by hand in the repo.
//!
//! The environment is *not* on this list: every subprocess runs with a cleared
//! environment and an explicit passthrough allowlist (see
//! [`passthrough_oci_env`]), so a stray `BUILDX_BUILDER` or `SOURCE_DATE_EPOCH`
//! cannot change the build behind the key's back.
//!
//! # The builder
//!
//! The builder is host `docker buildx` (a host capability, like `http_fetch`'s
//! network); a hermetic toolchain can replace it later without changing targets.
//!
//! It must be one that can **write an image archive to a file**. The plain
//! `docker` driver — what a stock Docker Engine selects by default — cannot: it
//! only loads or pushes into the daemon, so both `--output type=oci,dest=…` and
//! `type=docker,dest=…` fail on it, and with them every `docker_build` target
//! whatever its `format`. Either turn on the daemon's containerd image store, or
//! create a container builder and name it:
//!
//! ```console
//! $ docker buildx create --name heph --driver docker-container
//! ```
//!
//! ```python
//! docker_build(name = "img", builder = "heph", ...)
//! ```
//!
//! Which builder runs is a hashed input (`builder`), which is why
//! `BUILDX_BUILDER` is stripped from the build's environment.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hdriver_support::run_log::Streams;
use hexecrunner::RunnerRef;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::{Spec, TargetSpecCache};
use hproc::proc_exec;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

use super::{
    ImageFormat, basename, dep_files, dep_single_file, is_addr, normalize_platform, ws_path,
};

/// Where a run's tool output goes: the run's log.
///
/// Taken from `RunRequest` once and threaded through every tool invocation, so
/// a multi-command run writes every child's output to the same log, in order.
/// Under `log_capture` that log is the engine's writers and nothing else; on an
/// older host it is the target's own `log.txt` in the sandbox (appended to,
/// scrubbed of the run's credential secrets) plus the host's live sinks — the
/// file is what the failure box renders the tail of and `heph log` serves.
pub(crate) type ToolIo<'io> = hdriver_support::run_log::RunLog<'io>;

/// Take a run's log out of its request. See [`ToolIo`].
pub(crate) fn tool_io<'io>(req: &mut hplugin::driver::RunRequest<'_, 'io>) -> ToolIo<'io> {
    ToolIo::from_request(req, "log.txt")
}

/// Builds a container image from a Dockerfile with `docker buildx`. Requires a
/// running docker daemon and a builder that can export to a file, and is not
/// fully hermetic (see `builder`, `secrets`, and the module docs).
#[derive(Spec)]
struct DockerBuildSpec {
    /// The Dockerfile, as either a **target address** or a path. Default
    /// `Dockerfile`.
    ///
    /// An address — anything starting with `:` or `//`, e.g. `":dockerfile"` or
    /// `"//base:Dockerfile"` — makes the target producing it a dep of this one,
    /// staged and hashed on its own. That is the form to reach for when the
    /// Dockerfile is generated, or lives in another package: no `context` entry
    /// and no path spelling, and the target that produces it is what the cache
    /// key follows.
    ///
    /// ```python
    /// docker_build(name = "img", dockerfile = ":dockerfile", context = [":srcs"])
    /// ```
    ///
    /// A path is relative to the target's package, and names a file some
    /// `context` dep must materialize (a plain checked-in `Dockerfile` comes
    /// from the `fs` provider). A relative path may reach into a sibling package
    /// (`../base/Dockerfile`); absolute paths are rejected, since a host file
    /// outside the sandbox is not a declared input and its edits would never
    /// invalidate the cache.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    dockerfile: Option<String>,
    /// Build-context dependencies, grouped by name → list of target addresses.
    ///
    /// These, and only these, are what the build sees: heph's own deps (the
    /// builder-platform probe, `bases` layouts) and the target's own output
    /// archive are all kept out of the context deliberately.
    /// Every file these targets produce is materialized into the sandbox at its
    /// **workspace-relative** path, and the sandbox workspace root is the
    /// `docker build` context — so a dep from any package is visible, and
    /// `COPY` paths are workspace-relative (`COPY cmd/server/bin /usr/bin/`).
    /// These are hashed inputs: an unchanged context is a cache hit (no rebuild).
    ///
    /// Each group is also exported as a `SRC_<GROUP>` build arg holding the
    /// context-relative paths that group produced, so a Dockerfile can consume
    /// it without hardcoding layout:
    ///
    /// ```dockerfile
    /// ARG SRC_BIN
    /// COPY ${SRC_BIN} /usr/bin/server
    /// ```
    ///
    /// The default (unnamed) group is `SRC`. Group names are uppercased and
    /// non-alphanumerics become `_`, matching `exec`'s `SRC_*` convention.
    context: HashMap<String, Vec<String>>,
    /// Build-context dependencies that differ **per platform**, keyed by
    /// platform → the same `{group: [addr]}` shape as `context`.
    ///
    /// One buildx invocation builds every platform from one context, so a dep
    /// that differs by architecture cannot simply go in `context`: two variants
    /// of one target produce the same workspace-relative path and collide. Each
    /// platform's deps stage under their own prefix instead, and the Dockerfile
    /// selects with BuildKit's own `TARGETPLATFORM`:
    ///
    /// ```python
    /// platforms = ["linux/amd64", "linux/arm64"],
    /// context_by_platform = {
    ///     "linux/amd64": {"bin": ["//cmd/server:bin@v=linux_amd64"]},
    ///     "linux/arm64": {"bin": ["//cmd/server:bin@v=linux_arm64"]},
    /// },
    /// ```
    ///
    /// ```dockerfile
    /// ARG TARGETPLATFORM
    /// ARG CTX_BY_PLATFORM
    /// ARG SRC_BIN
    /// COPY ${CTX_BY_PLATFORM}/${TARGETPLATFORM}/${SRC_BIN} /usr/bin/server
    /// ```
    ///
    /// `SRC_<GROUP>` is relative to the platform prefix, so the group must
    /// produce the same paths on every platform — the usual case, one target
    /// built two ways. Groups here may not reuse a `context` group name, every
    /// platform in `platforms` must have an entry (and vice versa), and
    /// `platforms` must be explicit: the builder's default is not known until
    /// the build runs, so heph could not tell you which key to write.
    context_by_platform: HashMap<String, HashMap<String, Vec<String>>>,
    /// Base images, by build-context name → a single `oci_pull` (or `docker_build`)
    /// target address. Wired to `docker buildx --build-context <name>=…` so the
    /// Dockerfile can `FROM <name>` a base heph produced, instead of a registry
    /// ref BuildKit resolves on its own (which is neither hashed nor sandboxed).
    ///
    /// ```python
    /// bases = {"base": ":alpine"}      # Dockerfile: FROM base
    /// ```
    ///
    /// The name also works as a multi-stage source — `COPY --from=base /x /x`
    /// pulls files out of it without a `FROM`.
    ///
    /// The referenced target must expose an OCI **layout directory** — that is
    /// `oci_pull(layout = True)`. For a multi-platform build it must also be
    /// `all_platforms = True`: a layout holding one instance has no manifest for
    /// the other platforms, and the build fails on whichever one it was not
    /// pulled for. Hashed inputs, like `context`.
    bases: HashMap<String, Vec<String>>,
    /// Archive format: `oci` (default) or `docker`.
    format: ImageFormat,
    /// `--build-arg` values passed to the build. Hashed (they change the image).
    /// A key may not contain `=` — docker would re-split it and silently take a
    /// different name/value pair than the one written here.
    ///
    /// Deferrable, each value (never a key): `${read://pkg:name}` is the
    /// contents of that target's single output. `${runtime_read://pkg:name}`
    /// is refused: a Dockerfile can use an arg to select what is built
    /// (`ARG D` then `FROM alpine@sha256:${D}`, `COPY --from=${X}`,
    /// `BUILDKIT_SYNTAX`), and a key that does not move with it would serve a
    /// stale base on a hit. Other text, `$$` and `${HOME}` included, is passed
    /// as written.
    build_args: HashMap<String, Deferred<String>>,
    /// Build a specific stage (`--target`) of a multi-stage Dockerfile, i.e. the
    /// name in `FROM … AS <stage>`. Named `stage` rather than buildx's `target`
    /// because a heph *target* is a different thing entirely.
    ///
    /// Deferrable: `${read://…}` only, since it chooses what is built.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    stage: Option<Deferred<String>>,
    /// Output archive filename, relative to the target's package. Must be a bare
    /// filename. Default `<target name>.tar`, so two image targets in one package
    /// do not declare the same output path.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    out: Option<String>,
    /// Target platforms (`--platform`), e.g. `["linux/amd64", "linux/arm64"]`.
    ///
    /// Left empty, the builder's own default platform is resolved at parse time
    /// (`docker buildx inspect --bootstrap`) and folded into the cache key —
    /// otherwise an arm64 laptop and an amd64 CI runner would compute the same
    /// key for different images and trade wrong-architecture artifacts through
    /// the remote cache.
    ///
    /// Multi-platform builds need a container-driver builder — see `builder`;
    /// the default daemon builder only builds one platform, and
    /// `format = "docker"` cannot hold a manifest list at all.
    platforms: Vec<String>,
    /// The buildx builder to build on (`docker buildx --builder`), e.g. a
    /// `docker buildx create --name multi --driver docker-container` instance.
    /// Left unset, buildx's own current builder is used.
    ///
    /// This is the attribute to reach for when a multi-platform build fails with
    /// "Multi-platform build is not supported for the docker driver": the
    /// default daemon builder cannot produce a manifest list, a
    /// `docker-container` one can.
    ///
    /// ```python
    /// docker_build(name = "img", builder = "multi",
    ///           platforms = ["linux/amd64", "linux/arm64"])
    /// ```
    ///
    /// It is a **hashed input**, and it is why `BUILDX_BUILDER` is stripped from
    /// the build's environment: which builder runs decides the platforms, the
    /// BuildKit version and the layer cache behind the image, so it has to be
    /// stated in the BUILD file where it lands in the cache key — not inherited
    /// from whichever shell happened to launch heph.
    ///
    /// What is hashed is the *name*. Two machines whose `multi` builders differ
    /// still agree on the key, the same way they do for the `docker` version
    /// itself; naming the builder narrows that gap, it does not close it.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    builder: Option<String>,
    /// BuildKit build secrets, as raw `--secret` specs, e.g.
    /// `["id=token,env=TOKEN"]`, consumed in the Dockerfile via
    /// `RUN --mount=type=secret`.
    ///
    /// The **spec string** is hashed; the secret's *value* is not, and cannot be
    /// (it would land in the `HEPH_DEBUG_HASH` trace). So a Dockerfile whose
    /// output depends on the secret's contents is not hermetic: rotating
    /// `TOKEN` does not invalidate the cache. Prefer secrets that gate *access*
    /// (a registry token) over ones that change the *result*.
    ///
    /// `src=` sources are rejected: the docker CLI resolves them against its own
    /// working directory, so the file would be read from outside the sandbox and
    /// would not be a declared input. Use `env=`, or stage the file through
    /// `context`.
    secrets: Vec<String>,
    /// SSH forwarding, as raw `--ssh` specs, e.g. `["default"]`, consumed via
    /// `RUN --mount=type=ssh`. Hashed as a string, with the same caveat as
    /// `secrets` — what the agent gives the build is not part of the key. `src=`
    /// sources are rejected for the same reason.
    ssh: Vec<String>,
    /// BuildKit `--cache-from` refs (registry or inline), e.g.
    /// `["type=registry,ref=reg/img:cache"]`. A build *optimization* — excluded
    /// from the input hash, so changing it never busts the heph cache.
    ///
    /// Deferrable, each entry. `${runtime_read://pkg:name}` inherits the
    /// field's existing exemption: the text is off the def hash, and so is
    /// the producer. `${read://pkg:name}` is taken too, and adds a hashed edge:
    /// a rebuild whenever the producer changes, so extra misses, never a
    /// wrong build.
    cache_from: Vec<Deferred<String>>,
    /// BuildKit `--cache-to` refs, e.g.
    /// `["type=registry,ref=reg/img:cache,mode=max"]` or `["type=inline"]`.
    /// A build optimization — excluded from the input hash, although
    /// `type=inline` writes cache metadata into the image config.
    ///
    /// Deferrable, each entry, as `cache_from`.
    cache_to: Vec<Deferred<String>>,
    /// Caching for the built archive. Defaults to on for both the local and
    /// remote cache. `cache = False` disables both; the dict form
    /// `{enabled, remote, history}` toggles them independently.
    cache: TargetSpecCache,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

/// Where the build's Dockerfile comes from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum DockerfileSource {
    /// A workspace-relative path (the spec's package-relative value joined onto
    /// the package), resolved against the sandbox workspace root. Some `context`
    /// dep has to put it there.
    Path(String),
    /// A target that produces it, staged as this target's own dep input under
    /// [`DOCKERFILE_ORIGIN`]. Its address is not hashed — the input's content
    /// hash is what the key follows, so two targets producing identical bytes
    /// are correctly one cache entry.
    Dep,
}

/// Origin id of the `dockerfile = ":target"` dep input.
const DOCKERFILE_ORIGIN: &str = "dockerfile";

/// Origin id of the builder-platform probe dep, present only when `platforms`
/// is empty.
pub(crate) const PLATFORM_ORIGIN: &str = "builder_platform";

/// The build-context subdirectory each platform's `context_by_platform` deps
/// stage under, exported to the Dockerfile as `CTX_BY_PLATFORM`. Inside the
/// context on purpose — unlike heph's own deps, the build has to read these.
const PLATFORM_CTX_PREFIX: &str = ".heph/ctx";

/// Build arg naming [`PLATFORM_CTX_PREFIX`], so a Dockerfile never hardcodes
/// heph's staging layout.
const PLATFORM_CTX_ARG: &str = "CTX_BY_PLATFORM";

/// A platform as a single path/id segment: `linux/arm64` → `linux_arm64`.
///
/// An origin id becomes a `input_<id>.list` filename, so it cannot carry the
/// `/` a platform string has.
fn platform_segment(platform: &str) -> String {
    platform.replace('/', "_")
}

/// Origin id for a per-platform context dep. The platform is *in* the id so a
/// `HEPH_DEBUG_HASH` trace names the arm64 binary rather than "a context dep".
fn platform_ctx_origin(platform: &str, group: &str, i: usize) -> String {
    format!(
        "context_by_platform|{}|{group}|{i}",
        platform_segment(platform)
    )
}

/// Origin id for the i-th dep of `context` group `group`.
fn context_origin(group: &str, i: usize) -> String {
    format!("context|{group}|{i}")
}

/// Stage each per-platform dep into the build context under its own platform
/// prefix, by hard link.
///
/// The deps unpack outside the context (one root per platform, so two variants
/// of one target do not collide on a shared path), but the build has to *read*
/// them — so they are linked into `<ws>/.heph/ctx/<platform>/…` here. Links, not
/// copies: the bytes are already staged, and a binary per platform per image is
/// exactly the thing not worth copying twice.
fn link_platform_contexts(
    req: &ManagedRunRequest<'_, '_>,
    def: &DockerBuildDef,
    context_dir: &Path,
) -> anyhow::Result<()> {
    for (platform, group, addrs) in &def.platform_contexts {
        let seg = platform_segment(platform);
        let root = req.sandbox_dir.join(format!("exec_{seg}_{group}"));
        let dest_root = context_dir.join(PLATFORM_CTX_PREFIX).join(platform);
        for i in 0..addrs.len() {
            for path in dep_files(req, &platform_ctx_origin(platform, group, i))? {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                let dest = dest_root.join(rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create {parent:?}"))?;
                }
                // Fall back to a copy when the link cannot be made (a different
                // filesystem, or the sandbox already placed the file).
                if std::fs::hard_link(&path, &dest).is_err() && !dest.exists() {
                    std::fs::copy(&path, &dest)
                        .with_context(|| format!("stage {path:?} into the context at {dest:?}"))?;
                }
            }
        }
    }
    Ok(())
}

/// Unpack root for every dep that must **not** be part of the build context.
///
/// A dep with no `unpack_root` annotation materializes at the sandbox workspace
/// dir — which is exactly what `run` hands buildx as the build context. That is
/// right for `context` groups, whose whole purpose is to be in it, and wrong for
/// everything else: heph's own plumbing would ship inside the user's image on a
/// `COPY . /app`, and a `bases` layout (hundreds of MB) would be transferred to
/// BuildKit as context bytes *on top of* being read through `--build-context`.
///
/// Worse than either, silently: whether the probe file exists at all depends on
/// whether `platforms` is set, so adding `platforms = [...]` would change the
/// built image's contents with no error and nothing to point at.
///
/// These land in `<sandbox>/exec_<root>` instead. Both consumers read absolute
/// paths out of the dep's list file ([`dep_single_file`],
/// [`resolve_named_contexts`]), so where they land is immaterial to them.
fn out_of_context_root(origin: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("unpack_root".to_string(), format!("oci_{origin}"))])
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DockerBuildDef {
    dockerfile: DockerfileSource,
    /// Workspace-relative output archive path (its basename is written into the
    /// sandbox package dir at run time).
    out: String,
    /// Workspace-relative digest output path.
    digest_out: String,
    format: ImageFormat,
    /// Sorted for a stable hash. Unresolved, as `stage`, `cache_from` and
    /// `cache_to` are: `Deferred` hashes and serializes as the text the BUILD
    /// file wrote, so a literal keeps the def hash it had as a `String`.
    build_args: BTreeMap<String, Deferred<String>>,
    stage: Option<Deferred<String>>,
    /// Platforms as written by the user. Empty means "whatever the builder
    /// defaults to", which arrives at run time from the [`platform`] probe dep —
    /// and reaches the cache key as that dep's content hash.
    platforms: Vec<String>,
    /// The buildx builder (`--builder`), as written by the user. `None` means
    /// buildx's current builder.
    builder: Option<String>,
    /// Sorted before hashing: `--secret a --secret b` and `--secret b --secret a`
    /// produce the same image, so they must produce the same key.
    secrets: Vec<String>,
    /// Sorted before hashing, as `secrets`.
    ssh: Vec<String>,
    /// `context` as `(group, normalized addresses)`, sorted by group, addresses
    /// in declaration order.
    ///
    /// The **addresses**, not just the group names, and this is load-bearing:
    /// `hashin` folds a *sorted, unlabeled multiset* of dep hashouts
    /// (`engine/meta.rs`), with no origin_id, no address, and no output-group
    /// selector — `inputs_result_meta` folds every group a dep has regardless of
    /// the `|group` on the ref. So `{"a": [":x"], "b": [":y"]}` and the swap
    /// reached the key identically while producing different `SRC_A` / `SRC_B`
    /// build args, and `[":bin|release"]` and `[":bin|debug"]` were one entry.
    ///
    /// Normalized (`//pkg:name`, not the BUILD-file spelling) so `:x` and
    /// `//app:x` in package `app` stay one key.
    context: Vec<(String, Vec<String>)>,
    /// `context_by_platform` as `(platform, group, normalized addresses)`,
    /// sorted by platform then group.
    ///
    /// Same reason as [`context`](Self::context), with the platform as an extra
    /// coordinate: swapping which platform gets which target left the key
    /// untouched and put the amd64 binary in the arm64 image.
    platform_contexts: Vec<(String, String, Vec<String>)>,
    /// Named build contexts (`--build-context <name>=…`) for base images, as
    /// `(name, normalized address)`, sorted by name. The address is hashed for
    /// the same reason as [`context`](Self::context) — swapping two bases
    /// between their names changes which image each `FROM` resolves to.
    bases: Vec<(String, String)>,
    /// Layer-cache sources — NOT hashed (build optimization only).
    cache_from: Vec<Deferred<String>>,
    /// Layer-cache destinations — NOT hashed.
    cache_to: Vec<Deferred<String>>,
}

/// The deferrable fields of a [`DockerBuildDef`], resolved at run: what
/// [`build_argv`] passes to buildx.
#[derive(Debug, Default, PartialEq, Eq)]
struct BuildValues {
    build_args: BTreeMap<String, String>,
    stage: Option<String>,
    cache_from: Vec<String>,
    cache_to: Vec<String>,
}

impl BuildValues {
    /// Resolve `def`'s deferrable fields against the run's deferred values.
    fn resolve(
        def: &DockerBuildDef,
        req: &hplugin::driver::RunRequest<'_, '_>,
    ) -> anyhow::Result<Self> {
        use super::{resolve_list, resolve_map, resolve_opt};
        Ok(BuildValues {
            build_args: resolve_map(req, "build_args", &def.build_args)?,
            stage: resolve_opt(req, "stage", def.stage.as_ref())?,
            cache_from: resolve_list(req, "cache_from", &def.cache_from)?,
            cache_to: resolve_list(req, "cache_to", &def.cache_to)?,
        })
    }

    /// `def`'s fields as written, for a test whose def holds no reference.
    #[cfg(test)]
    fn literal(def: &DockerBuildDef) -> Self {
        let raw = |v: &Deferred<String>| v.raw().to_string();
        BuildValues {
            build_args: def
                .build_args
                .iter()
                .map(|(k, v)| (k.clone(), raw(v)))
                .collect(),
            stage: def.stage.as_ref().map(raw),
            cache_from: def.cache_from.iter().map(raw).collect(),
            cache_to: def.cache_to.iter().map(raw).collect(),
        }
    }
}

/// Refuse, at parse, a reference kind a deferrable field does not take.
///
/// `build_args` and `stage` refuse `${runtime_read:}`: each can decide what
/// is built, and a runtime read is kept out of the key. The cache refs take
/// it: they are off the def hash already (see the field docs).
fn check_build_kinds(spec: &DockerBuildSpec) -> anyhow::Result<()> {
    use super::{LABEL_KINDS, check_list, check_map, selector_kinds};
    const BUILD_ARGS: hcore::template::FieldPolicy<'static> = selector_kinds(
        "a Dockerfile can use a build arg to select what is built (`FROM \
         alpine@sha256:${D}`, `COPY --from=${X}`, `BUILDKIT_SYNTAX`), so a hit would serve an \
         image built from another base",
    );
    const STAGE: hcore::template::FieldPolicy<'static> = selector_kinds(
        "`stage` chooses which stage is built, so a hit would serve an image built for another",
    );
    check_map("build_args", &spec.build_args, &BUILD_ARGS)?;
    if let Some(stage) = &spec.stage {
        hcore::template::check_field_kinds(&"stage", stage.raw(), &STAGE)?;
    }
    check_list("cache_from", &spec.cache_from, &LABEL_KINDS)?;
    check_list("cache_to", &spec.cache_to, &LABEL_KINDS)
}

/// Bump to invalidate cached builds when the output layout / arg recipe changes.
///
/// v2: build context rooted at the workspace dir (was the package dir), `SRC_*`
/// build args, `--build-context` bases, and the resolved builder platform in the
/// key. Every one of those changes what a given input set produces.
///
/// v3: the builder is selectable (`builder`) and hashed.
///
/// v4: platform strings are normalized before they reach the key, and
/// `context_by_platform` adds per-platform deps plus the `CTX_BY_PLATFORM` build
/// arg. Both change what a given input set produces.
///
/// v5: `context`, `context_by_platform` and `bases` hash the target *addresses*
/// they map each name to, not just the names. Correctness, not layout: `hashin`
/// folds an unlabeled multiset of dep hashouts, so swapping two groups' targets
/// left the key untouched while changing the `SRC_*` args and the `FROM`
/// resolution.
const DOCKER_BUILD_FORMAT_VERSION: u32 = 5;

impl Hash for DockerBuildDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        DOCKER_BUILD_FORMAT_VERSION.hash(state);
        match &self.dockerfile {
            DockerfileSource::Path(p) => {
                "path".hash(state);
                p.hash(state);
            }
            // The address is deliberately absent: the dep's own hashout covers
            // what it produced, and hashing the address too would split the
            // cache on a rename that changes nothing.
            DockerfileSource::Dep => "dep".hash(state),
        }
        self.out.hash(state);
        self.digest_out.hash(state);
        self.format.output_type().hash(state);
        self.build_args.hash(state);
        self.stage.hash(state);
        // Order is significant here and only here: `--platform a,b` and
        // `--platform b,a` order the manifest list's entries differently.
        self.platforms.hash(state);
        self.builder.hash(state);
        self.secrets.hash(state);
        self.ssh.hash(state);
        self.context.hash(state);
        self.bases.hash(state);
        self.platform_contexts.hash(state);
        // `cache_from` / `cache_to` are deliberately excluded: they select where
        // BuildKit may reuse layers from, which changes how long a build takes
        // and can change the exported layer digests (and `type=inline` writes
        // cache metadata into the image config), but never what the image
        // does. Editing their text does not bust an otherwise-valid heph entry,
        // and on a heph cache hit no build runs, so they have no effect at all.
        // A `${read://…}` in one is the exception: the host appends a hashed
        // edge to its producer, so a new value is a miss, never a wrong build.
    }
}

/// Uppercase a context group name into the `SRC_*` env/arg suffix, matching
/// `exec`'s convention so one Dockerfile idiom works across drivers.
fn arg_key_segment(group: &str) -> String {
    group
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// The `SRC_*` build-arg name for a context group. The default (unnamed) group
/// is plain `SRC`.
fn src_arg_name(group: &str) -> String {
    if group.is_empty() {
        "SRC".to_string()
    } else {
        format!("SRC_{}", arg_key_segment(group))
    }
}

/// Assemble the `docker buildx build` argv. Pure so it can be unit-tested
/// without a docker daemon. `argv[0]` is the docker binary.
///
/// `src_args` and `named_contexts` are resolved at run time (they name paths
/// inside the sandbox), so they arrive as parameters rather than living on the
/// def.
#[expect(
    clippy::too_many_arguments,
    reason = "pure argv assembly: every parameter is a distinct part of the command line, and \
              bundling them into a struct would only move the same list one level away"
)]
fn build_argv(
    docker_bin: &str,
    def: &DockerBuildDef,
    values: &BuildValues,
    context_dir: &Path,
    dockerfile_full: &Path,
    out_tar: &Path,
    metadata_file: &Path,
    named_contexts: &BTreeMap<String, String>,
    src_args: &BTreeMap<String, String>,
    // The builder's default platform, from the probe dep. `None` when
    // `platforms` is explicit and no probe was needed.
    probed_platform: Option<&str>,
) -> Vec<String> {
    let mut argv = vec![
        docker_bin.to_string(),
        "buildx".to_string(),
        "build".to_string(),
        "--file".to_string(),
        dockerfile_full.to_string_lossy().into_owned(),
        "--output".to_string(),
        format!(
            "type={},dest={}",
            def.format.output_type(),
            out_tar.to_string_lossy()
        ),
        "--metadata-file".to_string(),
        metadata_file.to_string_lossy().into_owned(),
    ];

    if let Some(builder) = &def.builder {
        argv.push("--builder".to_string());
        argv.push(builder.clone());
    }
    if let Some(stage) = &values.stage {
        argv.push("--target".to_string());
        argv.push(stage.clone());
    }
    // An explicit `platforms` wins; otherwise the probe dep's answer, so the
    // argv states exactly what the key hashed rather than re-deriving it from
    // whatever the builder happens to default to now.
    let platform = if def.platforms.is_empty() {
        probed_platform.map(str::to_string)
    } else {
        Some(def.platforms.join(","))
    };
    if let Some(platform) = platform {
        argv.push("--platform".to_string());
        argv.push(platform);
    }
    // BTreeMaps iterate sorted → deterministic argv.
    for (name, path) in named_contexts {
        argv.push("--build-context".to_string());
        argv.push(format!("{name}={path}"));
    }
    for (k, v) in src_args {
        argv.push("--build-arg".to_string());
        argv.push(format!("{k}={v}"));
    }
    for (k, v) in &values.build_args {
        argv.push("--build-arg".to_string());
        argv.push(format!("{k}={v}"));
    }
    for secret in &def.secrets {
        argv.push("--secret".to_string());
        argv.push(secret.clone());
    }
    for ssh in &def.ssh {
        argv.push("--ssh".to_string());
        argv.push(ssh.clone());
    }
    for from in &values.cache_from {
        argv.push("--cache-from".to_string());
        argv.push(from.clone());
    }
    for to in &values.cache_to {
        argv.push("--cache-to".to_string());
        argv.push(to.clone());
    }
    argv.push(context_dir.to_string_lossy().into_owned());
    argv
}

/// Extract the image digest from a `docker buildx --metadata-file` JSON blob.
fn parse_metadata_digest(metadata: &str) -> anyhow::Result<String> {
    let v: serde_json::Value =
        serde_json::from_str(metadata).context("parse buildx --metadata-file JSON")?;
    v.get("containerimage.digest")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .context("buildx metadata missing `containerimage.digest`")
}

/// Extract the builder's first (default) platform from `docker buildx inspect`
/// output, whose relevant line reads:
///
/// ```text
/// Platforms:  linux/arm64, linux/amd64, linux/amd64/v2
/// ```
///
/// The first entry is the one a build with no `--platform` produces.
pub(crate) fn parse_builder_platform(inspect_out: &str) -> anyhow::Result<String> {
    for line in inspect_out.lines() {
        let Some(rest) = line.trim().strip_prefix("Platforms:") else {
            continue;
        };
        if let Some(first) = rest.split(',').next() {
            let first = first.trim();
            if !first.is_empty() {
                return Ok(first.to_string());
            }
        }
    }
    anyhow::bail!("no `Platforms:` line in `docker buildx inspect` output: {inspect_out:?}")
}

/// Reject a `secret`/`ssh` spec whose source is a host file path. The docker CLI
/// resolves `src=` against its own cwd, so the file is read from outside the
/// sandbox and never enters the input hash — a build that depends on it is not
/// reproducible on another machine.
fn ensure_no_src_source(kind: &str, specs: &[String]) -> anyhow::Result<()> {
    for spec in specs {
        let has_src = spec.split(',').any(|part| {
            part.trim_start().starts_with("src=") || part.trim_start().starts_with("source=")
        });
        if has_src {
            anyhow::bail!(
                "`{kind}` spec {spec:?} uses a `src=` host path, which is read from outside the \
                 sandbox and is not a hashed input. Use `env=`, or stage the file through \
                 `context` and reference it from the Dockerfile."
            );
        }
    }
    Ok(())
}

pub struct Driver {
    docker_bin: String,
}

impl Default for Driver {
    fn default() -> Self {
        Driver::new()
    }
}

impl Driver {
    pub fn new() -> Self {
        Driver::with_binary("docker")
    }

    /// Build a driver that shells out to `bin` instead of `docker`. Public so
    /// tests (including out-of-crate e2e) can point it at a fake.
    pub fn with_binary(bin: impl Into<String>) -> Self {
        Driver {
            docker_bin: bin.into(),
        }
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "docker_build".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        DockerBuildSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec =
            DockerBuildSpec::from(&req.target_spec.config).context("parse docker_build config")?;
        check_build_kinds(&spec).with_context(|| addr.format())?;
        let pkg = addr.package.clone();
        let pkg_str = addr.package.as_str();

        let format = spec.format;

        let dockerfile_spec = spec.dockerfile.unwrap_or_else(|| "Dockerfile".to_string());
        let dockerfile_ref = if is_addr(&dockerfile_spec) {
            Some(
                TargetAddr::parse(&dockerfile_spec, &pkg)
                    .with_context(|| format!("parse `dockerfile` target {dockerfile_spec:?}"))?,
            )
        } else {
            None
        };
        let dockerfile = if dockerfile_ref.is_some() {
            DockerfileSource::Dep
        } else {
            anyhow::ensure!(
                !Path::new(&dockerfile_spec).is_absolute(),
                "`dockerfile` {dockerfile_spec:?} is an absolute path: it would be read from \
                 outside the sandbox and would not be a declared input, so edits to it could never \
                 invalidate the cache. Use a path relative to the package, or the address of a \
                 target that produces it."
            );
            DockerfileSource::Path(ws_path(pkg_str, &dockerfile_spec))
        };

        let out_rel = spec.out.unwrap_or_else(|| format!("{}.tar", addr.name));
        anyhow::ensure!(
            Path::new(&out_rel).file_name().map(std::ffi::OsStr::new) == Some(out_rel.as_ref()),
            "`out` {out_rel:?} must be a bare filename (no directory component)"
        );
        let out = ws_path(pkg_str, &out_rel);
        let digest_out = ws_path(pkg_str, &format!("{}.digest", addr.name));

        for key in spec.build_args.keys() {
            anyhow::ensure!(
                !key.contains('='),
                "build arg name {key:?} contains `=`; docker would re-split it and take a \
                 different name/value pair than the one written here"
            );
        }
        ensure_no_src_source("secrets", &spec.secrets)?;
        ensure_no_src_source("ssh", &spec.ssh)?;

        let platforms = spec
            .platforms
            .iter()
            .map(|p| normalize_platform(p))
            .collect::<anyhow::Result<Vec<_>>>()
            .context("`platforms`")?;

        // Every failure below is a hard parse error naming the fix. The one
        // outcome that must never ship is silently dropping a platform's deps:
        // that removes a binary from an image with no signal at all.
        // Checked before the per-entry loop: with no `platforms` every entry is
        // "not in platforms", which is a true but useless thing to say.
        anyhow::ensure!(
            spec.context_by_platform.is_empty() || !platforms.is_empty(),
            "`context_by_platform` requires an explicit `platforms = [...]`: the builder's \
             default platform is not known until the build runs, so heph cannot tell which key \
             to write."
        );

        let mut pbp: Vec<(String, HashMap<String, Vec<String>>)> = Vec::new();
        for (raw, groups) in &spec.context_by_platform {
            let platform = normalize_platform(raw).context("`context_by_platform` key")?;
            anyhow::ensure!(
                platforms.contains(&platform),
                "`context_by_platform` declares {raw:?}, which is not in `platforms` \
                 ({platforms:?}). Add it to `platforms`, or drop the block."
            );
            for group in groups.keys() {
                anyhow::ensure!(
                    !spec.context.contains_key(group),
                    "group {group:?} is in both `context` and `context_by_platform`; they would \
                     export the same SRC_{} build arg. Rename one.",
                    arg_key_segment(group)
                );
            }
            pbp.push((platform, groups.clone()));
        }
        pbp.sort_by(|a, b| a.0.cmp(&b.0));

        if !pbp.is_empty() {
            for platform in &platforms {
                anyhow::ensure!(
                    pbp.iter().any(|(p, _)| p == platform),
                    "`platforms` lists {platform:?} but `context_by_platform` has no entry for \
                     it. Every platform must be covered, or the build fails on that leg alone \
                     with a missing COPY path. Add: {platform:?}: {{...}}"
                );
            }
        }

        if platforms.len() > 1 && format == ImageFormat::Docker {
            anyhow::bail!(
                "`platforms` lists {} platforms but `format = \"docker\"`; a docker-format archive \
                 holds a single image, not a manifest list. Use the default `format = \"oci\"`.",
                platforms.len()
            );
        }

        // With no explicit `platforms` the builder picks, so ask it which one and
        // put the answer in the key — otherwise two hosts with different default
        // platforms compute the same key for different images.
        let builder = spec.builder.filter(|b| !b.is_empty());

        // Build-context inputs: every file these targets produce lands in the
        // sandbox at its workspace-relative path, and the workspace root is the
        // build context — so a dep from any package is reachable.
        let mut inputs: Vec<Input> = Vec::new();

        // `dockerfile = ":target"` is a dep in its own right, so the user does
        // not have to also list it in `context` and spell the path it lands at.
        if let Some(r#ref) = dockerfile_ref {
            inputs.push(Input {
                r#ref,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: DOCKERFILE_ORIGIN.to_string(),
                annotations: BTreeMap::new(),
                hashed: true,
                runtime: true,
            });
        }
        // With no explicit `platforms` the builder picks, and nothing else in
        // the key varies by platform — so depend on the probe target and let its
        // content hash carry the answer. An explicit `platforms` needs no probe
        // and declares no dep.
        if platforms.is_empty() {
            let probe = super::platform::addr_for(builder.as_deref());
            inputs.push(Input {
                r#ref: TargetAddr::parse(&probe, &pkg)
                    .with_context(|| format!("parse builder-platform probe addr {probe:?}"))?,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: PLATFORM_ORIGIN.to_string(),
                annotations: out_of_context_root(PLATFORM_ORIGIN),
                hashed: true,
                runtime: true,
            });
        }

        // Per-platform context deps: staged under their own platform prefix, so
        // two variants of one target no longer collide on a shared path.
        let mut platform_contexts: Vec<(String, String, Vec<String>)> = Vec::new();
        for (platform, groups) in &pbp {
            let mut names: Vec<&String> = groups.keys().collect();
            names.sort();
            for group in names {
                let mut addrs = Vec::new();
                let refs = groups.get(group).map_or(&[][..], Vec::as_slice);
                for (i, r) in refs.iter().enumerate() {
                    let origin = platform_ctx_origin(platform, group, i);
                    let r#ref = TargetAddr::parse(r, &pkg)?;
                    addrs.push(r#ref.to_string());
                    inputs.push(Input {
                        r#ref,
                        mode: InputMode::Standard,
                        origin: InputOrigin::Unspecified,
                        // Inside the context, under the platform's own prefix.
                        // Outside the context: unpacking two variants of one
                        // target at their shared workspace-relative path would
                        // collide. `run` links them into the context under
                        // their platform prefix.
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            format!("{}_{group}", platform_segment(platform)),
                        )]),
                        origin_id: origin,
                        hashed: true,
                        runtime: true,
                    });
                }
                platform_contexts.push((platform.clone(), group.clone(), addrs));
            }
        }

        let mut context_groups: Vec<String> = spec.context.keys().cloned().collect();
        // HashMap iteration order varies per process; sort so the def and the
        // input ordering are byte-stable across runs.
        context_groups.sort();
        let mut context: Vec<(String, Vec<String>)> = Vec::new();
        for group in &context_groups {
            let refs = spec.context.get(group).map_or(&[][..], Vec::as_slice);
            let mut addrs = Vec::new();
            for (i, r) in refs.iter().enumerate() {
                let r#ref = TargetAddr::parse(r, &pkg)?;
                addrs.push(r#ref.to_string());
                inputs.push(Input {
                    r#ref,
                    mode: InputMode::Standard,
                    origin: InputOrigin::Unspecified,
                    origin_id: context_origin(group, i),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                });
            }
            context.push((group.clone(), addrs));
        }

        // Base images: one dep each, consumed as a named `--build-context`.
        let mut base_names: Vec<String> = spec.bases.keys().cloned().collect();
        base_names.sort();
        let mut bases: Vec<(String, String)> = Vec::new();
        for name in &base_names {
            anyhow::ensure!(
                !name.is_empty(),
                "`bases` keys name a Dockerfile `FROM` target and cannot be empty"
            );
            let refs = spec.bases.get(name).map_or(&[][..], Vec::as_slice);
            let [image] = refs else {
                anyhow::bail!(
                    "`bases` entry {name:?} lists {} targets; a build context names exactly one \
                     image",
                    refs.len()
                );
            };
            let r#ref = TargetAddr::parse(image, &pkg)?;
            bases.push((name.clone(), r#ref.to_string()));
            inputs.push(Input {
                r#ref,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: format!("base|{name}"),
                annotations: out_of_context_root(&format!("base_{}", arg_key_segment(name))),
                hashed: true,
                runtime: true,
            });
        }

        let mut secrets = spec.secrets;
        secrets.sort();
        let mut ssh = spec.ssh;
        ssh.sort();

        let def = DockerBuildDef {
            dockerfile,
            out: out.clone(),
            digest_out: digest_out.clone(),
            format,
            build_args: spec.build_args.into_iter().collect(),
            stage: spec.stage,
            platforms,
            builder,
            secrets,
            ssh,
            context,
            bases,
            platform_contexts,
            cache_from: spec.cache_from,
            cache_to: spec.cache_to,
        };

        let hash = {
            let mut h = DebugHasher::new(Xxh3Default::new(), || {
                format!("docker_build_{}", addr.format())
            });
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs: vec![
                    Output {
                        group: String::new(),
                        paths: vec![OutPath {
                            content: Content::FilePath(out),
                            codegen_tree: CodegenMode::None,
                            collect: true,
                        }],
                    },
                    Output {
                        group: "digest".to_string(),
                        paths: vec![OutPath {
                            content: Content::FilePath(digest_out),
                            codegen_tree: CodegenMode::None,
                            collect: true,
                        }],
                    },
                ],
                cache: spec.cache.into(),
                hash,
                resources: spec.resources,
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
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<DockerBuildDef>().clone();
        let pkg_dir = req.sandbox_pkg_dir.clone();
        // The build context root is the sandbox *workspace* dir, not the package
        // dir: a `context` dep from another package materializes at its own
        // workspace-relative path, and a package-rooted context would not see
        // it. Dockerfile `COPY` paths are therefore workspace-relative.
        let context_dir = req.sandbox_ws_dir.clone();

        let dockerfile_full = match &def.dockerfile {
            // The dep staged it; its own list file says where.
            DockerfileSource::Dep => dep_single_file(&req, DOCKERFILE_ORIGIN)
                .context("docker_build: resolving the `dockerfile` target's output")?,
            DockerfileSource::Path(rel) => {
                let full = context_dir.join(rel);
                anyhow::ensure!(
                    full.exists(),
                    "docker_build: Dockerfile {rel:?} not found in the build context — declare the \
                     target that produces it in `context`, or set `dockerfile` to that target's \
                     address. Paths are workspace-relative (e.g. \"app/Dockerfile\")."
                );
                full
            }
        };

        // `parse` declared both of these in the package dir, and that is where
        // they have to end up for collection to find them.
        let out_name = basename(&def.out)?;
        let final_tar = pkg_dir.join(out_name);
        let digest_path = pkg_dir.join(basename(&def.digest_out)?);

        // The build writes the archive *outside* the workspace dir, then it is
        // moved into place below. The workspace dir is the build context, so
        // building straight into it would put the archive inside the context
        // that produces it: a wildcard `COPY` would pull the in-progress image
        // into the image, and BuildKit would be walking a tree the build is
        // still growing. Same reason the metadata file lands out here.
        let build_tar = req.sandbox_dir.join(out_name);
        let metadata_file = req.sandbox_dir.join("oci-metadata.json");

        // The probe dep's file holds the platform the key was computed from.
        let probed_platform = if def.platforms.is_empty() {
            let path = dep_single_file(&req, PLATFORM_ORIGIN)
                .context("docker_build: locating the builder-platform probe output")?;
            let raw = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("read builder platform {path:?}"))?;
            Some(raw.trim().to_string())
        } else {
            None
        };

        link_platform_contexts(&req, &def, &context_dir)
            .context("staging per-platform context deps")?;

        let named_contexts = resolve_named_contexts(&req, &def)?;
        let src_args = resolve_src_args(&req, &def, &context_dir)?;
        let values = BuildValues::resolve(&def, &req.request)?;
        let argv = build_argv(
            &self.docker_bin,
            &def,
            &values,
            &context_dir,
            &dockerfile_full,
            &build_tar,
            &metadata_file,
            &named_contexts,
            &src_args,
            probed_platform.as_deref(),
        );

        let addr = req.request.target.addr.format();
        let mut io = tool_io(&mut req.request);
        // Both streams are the builder's log: BuildKit's progress on stderr, its
        // status lines on stdout. The digest comes from the metadata file.
        run_tool(
            argv,
            &context_dir,
            "docker buildx build",
            Streams::BOTH,
            &mut io,
            ctoken,
        )
        .await
        .map_err(|e| build_error_hint(e, &def, &addr))?;

        let metadata = tokio::fs::read_to_string(&metadata_file)
            .await
            .with_context(|| format!("read buildx metadata {metadata_file:?}"))?;
        let digest = parse_metadata_digest(&metadata)?;

        // Same filesystem (both live under the sandbox), so this is a rename,
        // not a copy of the whole image.
        tokio::fs::rename(&build_tar, &final_tar)
            .await
            .with_context(|| format!("move the built archive {build_tar:?} to {final_tar:?}"))?;
        tokio::fs::write(&digest_path, &digest)
            .await
            .with_context(|| format!("write digest {digest_path:?}"))?;

        Ok(ManagedRunResponse::default())
    }
}

/// Turn a `docker buildx build` failure into one the user can act on.
///
/// BuildKit's own message stays in the target's log — it is usually the
/// specific one, and the failure box shows it — and the heph-side remedy is
/// layered on top for the two failures whose fix lives in
/// the BUILD file rather than in the Dockerfile.
fn build_error_hint(e: anyhow::Error, def: &DockerBuildDef, addr: &str) -> anyhow::Error {
    let text = failure_text(&e);

    // The `docker` driver (a plain daemon builder without the containerd image
    // store) has no file exporters at all: it can only load or push into the
    // daemon. `docker_build` always writes an archive, so on such a builder *every*
    // build fails, whatever `format` says — and BuildKit's message names the
    // exporter without saying how to get one.
    if text.contains("exporter is not supported for the docker driver") {
        let fix = match &def.builder {
            Some(b) => format!(
                "builder {b:?} uses the `docker` driver, which cannot write an image archive to a \
                 file. Recreate it with `docker buildx create --name {b} --driver docker-container`"
            ),
            None => "the current buildx builder uses the `docker` driver, which cannot write an \
                     image archive to a file. Create one that can — `docker buildx create --name \
                     heph --driver docker-container` — and select it with `builder = \"heph\"`"
                .to_string(),
        };
        return e.context(format!(
            "docker_build {addr}: {fix} (or turn on the daemon's containerd image store, which gives \
             the `docker` driver the same exporters)"
        ));
    }

    if def.platforms.len() <= 1 {
        return e.context(format!("docker_build {addr}"));
    }
    // The two ways a multi-platform build fails that a single-platform one
    // cannot: the builder does not do them at all, and a single-instance base
    // has no manifest for the other platforms. Both read as an opaque BuildKit
    // error otherwise.
    let bases = if def.bases.is_empty() {
        String::new()
    } else {
        format!(
            ", and every base in `bases` ({}) must be pulled with `all_platforms = True`",
            def.bases
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let builder = def.builder.as_deref().map_or_else(
        || {
            "multi-platform builds need a container builder — create one with `docker buildx \
             create --name multi --driver docker-container` and select it with `builder = \
             \"multi\"`"
                .to_string()
        },
        |b| {
            format!(
                "multi-platform builds need a container builder — check that {b:?} is one \
                 (`docker buildx inspect {b}` should say `Driver: docker-container`)"
            )
        },
    );
    e.context(format!("docker_build {addr}: {builder}{bases}"))
}

/// Host env vars forwarded to `docker`. Everything else is cleared
/// (`proc_exec::Spec` populates a cleared environment from this list), so a
/// stray `BUILDX_BUILDER` or `SOURCE_DATE_EPOCH` cannot change the image behind
/// the cache key's back.
///
/// What is passed and why:
/// - `PATH` — resolve the `docker` binary and the credential helpers it execs
///   (`docker-credential-*`).
/// - `HOME`, `DOCKER_CONFIG`, `REGISTRY_AUTH_FILE`, `XDG_RUNTIME_DIR` — locate
///   the registry credentials. Auth decides whether a pull/push is permitted,
///   never what the resulting bytes are, so it is deliberately not hashed.
/// - `DOCKER_HOST`, `DOCKER_CONTEXT` — which daemon to talk to. Hashed via
///   [`DockerBuildDef::builder_platform`] instead of directly: what matters for the
///   artifact is the platform the selected builder produces, not its address.
/// - TLS/proxy vars — needed on hosts behind a MITM proxy or with a non-default
///   CA bundle, exactly as `plugin-nix` passes them.
///
/// Deliberately NOT passed: `BUILDX_BUILDER`, `BUILDKIT_HOST`,
/// `DOCKER_DEFAULT_PLATFORM`, `SOURCE_DATE_EPOCH`, `DOCKER_BUILDKIT` — each
/// changes the output while the def hash stays put. A user who needs one of
/// these wants a spec field, not an ambient variable: `BUILDX_BUILDER` has one
/// (`builder`), which is hashed, and `DOCKER_DEFAULT_PLATFORM` is what
/// `platforms` is for.
fn passthrough_oci_env() -> Vec<(OsString, OsString)> {
    let mut out = Vec::new();
    for name in &[
        "PATH",
        "HOME",
        "DOCKER_CONFIG",
        "REGISTRY_AUTH_FILE",
        "XDG_RUNTIME_DIR",
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "https_proxy",
        "http_proxy",
        "no_proxy",
    ] {
        if let Ok(v) = std::env::var(name) {
            out.push((OsString::from(name), OsString::from(v)));
        }
    }
    out
}

/// How much of a failed tool's stderr is quoted in the error. The full stream
/// was already relayed to the user's terminal; the error only needs enough tail
/// to name the cause without pasting a multi-megabyte BuildKit log into the
/// failure registry.
const ERR_TAIL_BYTES: usize = 8 * 1024;

/// Ring buffer holding the last [`ERR_TAIL_BYTES`] bytes of a stream. Bounded so
/// a chatty build cannot grow the driver's memory with a log nobody will read.
#[derive(Default)]
struct TailBuf {
    buf: Vec<u8>,
    truncated: bool,
}

impl TailBuf {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        if self.buf.len() > ERR_TAIL_BYTES {
            let drop_to = self.buf.len() - ERR_TAIL_BYTES;
            self.buf.drain(..drop_to);
            self.truncated = true;
        }
    }

    fn render(&self) -> String {
        let text = String::from_utf8_lossy(&self.buf);
        if self.truncated {
            format!("…(earlier output truncated)…{text}")
        } else {
            text.into_owned()
        }
    }
}

/// Spawn a host tool, relay its output to the user, and wait for it — killing
/// the child if the request is cancelled.
///
/// This goes through `hproc::proc_exec` rather than `std::process::Command` for
/// four reasons, all of which a container build makes acute: the child is
/// `SIGKILL`ed on cancel (a detached `docker buildx` would otherwise keep
/// streaming into a sandbox the cleaner is deleting, and park runtime shutdown
/// until it finished), the environment is cleared and explicitly repopulated,
/// the working directory is explicit, and the wait does not ride the
/// `spawn_blocking` waker that `hcore::blocking` documents as lossy on macOS.
///
/// Only the `streams` that are log reach `io`, as they arrive and in arrival
/// order; a data stream (an `inspect`'s answer) is never the run's log.
///
/// Returns captured stdout — for every command here a short answer or status
/// line, while BuildKit's megabytes of progress go to stderr.
pub(crate) async fn run_tool(
    argv: Vec<String>,
    cwd: &Path,
    what: &'static str,
    streams: Streams,
    io: &mut ToolIo<'_>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<String> {
    if ctoken.is_cancelled() {
        return Err(anyhow::Error::new(hplugin::error::CancelledError)).context(what);
    }
    let (bin, args) = argv.split_first().context("empty argv (internal bug)")?;

    let spec = proc_exec::Spec {
        program: PathBuf::from(bin),
        args: args.iter().map(OsString::from).collect(),
        env: passthrough_oci_env(),
        cwd: cwd.to_path_buf(),
        stdin: proc_exec::StdioSpec::Null,
        stdout: proc_exec::StdioSpec::Piped,
        stderr: proc_exec::StdioSpec::Piped,
        // setsid: buildx forks helper processes (and the docker CLI forks
        // credential helpers); the supervisor's killpg needs the whole group.
        setsid: true,
        ctty: false,
    };

    // Always the local runner: `docker buildx` is a host tool this driver
    // invokes for itself, not the target's command, so it does not inherit the
    // target's execution environment.
    let (spawned, _) = hexecrunner::spawn_io(RunnerRef::local(), spec, ctoken).await?;
    let handle = spawned.map_err(|e| missing_tool_error(e, bin, what))?;

    let mut out_tail = TailBuf::default();
    let mut err_tail = TailBuf::default();
    let mut captured = Vec::new();

    // `drive` waits on its own task (the cancellation escalation, SIGINT →
    // grace → SIGKILL, rides inside it) and bounds the drain once the child
    // exits, so a helper buildx left holding the pipe cannot hold the run.
    let wait_res = io
        .drive(handle, streams, ctoken, |stream, chunk| match stream {
            proc_exec::StreamId::Stdout => {
                out_tail.push(chunk);
                captured.extend_from_slice(chunk);
            }
            proc_exec::StreamId::Stderr => err_tail.push(chunk),
        })
        .await
        .with_context(|| format!("run {what}"))?;

    let status = match wait_res {
        Ok(s) => s,
        Err(e) if ctoken.is_cancelled() => {
            return Err(anyhow::Error::new(hplugin::error::CancelledError))
                .with_context(|| format!("{what}: {e}"));
        }
        Err(e) => return Err(anyhow::Error::new(e)).with_context(|| format!("wait for {what}")),
    };

    if !status.success() {
        let tail = err_tail.render();
        let (tail, tail_logged) = if tail.trim().is_empty() {
            (out_tail.render(), streams.stdout)
        } else {
            (tail, streams.stderr)
        };
        // The tool's output is in the target's log — the engine's, under
        // `log_capture`, or the plugin's own `log.txt`, returned as the
        // failure's `Log` artifact — and the failure box renders its tail, the
        // same shape an `exec` target's failure has. Pasting it into the
        // message as well printed BuildKit's whole progress inline with the
        // error. Only an own log that could not be opened, or a tail from a
        // stream that is not log (a failed `inspect`'s stdout), leaves the
        // message as the one place the output survives.
        let log = io.log_artifact();
        let failed = ToolFailed {
            what,
            status: status.to_string(),
            tail: tail.trim_end().to_string(),
            logged: tail_logged && (io.is_captured() || log.is_some()),
        };
        let process = anyhow::Error::new(hplugin::error::ProcessFailed::from_status(status));
        return Err(match log {
            Some(log) => hplugin::error::with_failure_artifacts(process, vec![log]).context(failed),
            None if failed.logged => process.context(failed),
            None => anyhow::Error::msg(failed),
        });
    }

    Ok(String::from_utf8_lossy(&captured).into_owned())
}

/// A host tool exited non-zero. Its output is in the target's log; the tail is
/// kept here, out of the message, so [`build_error_hint`] can still recognise
/// BuildKit's failure without the error reprinting the log.
#[derive(Debug)]
pub(crate) struct ToolFailed {
    what: &'static str,
    status: String,
    tail: String,
    /// The output reached the target's log. When it did not, the message is
    /// the only place it survives, so the tail is printed.
    logged: bool,
}

impl std::fmt::Display for ToolFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.logged {
            write!(f, "{} failed", self.what)
        } else {
            write!(f, "{} failed ({}): {}", self.what, self.status, self.tail)
        }
    }
}

/// The text a failure hint matches on: the message, plus the tool's output tail
/// that a logged [`ToolFailed`] keeps out of it.
fn failure_text(e: &anyhow::Error) -> String {
    let msg = hcore::hmemoizer::chain_message(e);
    match e.downcast_ref::<ToolFailed>() {
        Some(t) if t.logged => format!("{msg}\n{}", t.tail),
        _ => msg,
    }
}

/// Turn the bare `No such file or directory` a missing tool produces into
/// something the reader can act on. `docker` is a host capability
/// heph does not install, so "not found" is a routine first-run state, not an
/// internal error.
fn missing_tool_error(e: std::io::Error, bin: &str, what: &str) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        let hint = match Path::new(bin).file_name().and_then(|n| n.to_str()) {
            Some("docker") => " — install Docker (the `docker_build` driver needs `docker buildx`)",
            _ => "",
        };
        anyhow::anyhow!("{what}: `{bin}` not found on PATH{hint}")
    } else {
        anyhow::Error::new(e).context(format!("{what}: spawn `{bin}`"))
    }
}

/// Build the `SRC_*` build args: for each context group, the paths that group
/// produced, expressed relative to the build context root so a Dockerfile can
/// `COPY ${SRC_FOO} …` directly.
///
/// Multiple paths in one group are space-separated, matching what `COPY` accepts
/// and what `exec`'s `SRC_*` env vars already do.
fn resolve_src_args(
    req: &ManagedRunRequest<'_, '_>,
    def: &DockerBuildDef,
    context_dir: &Path,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut by_group: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Per-platform groups: paths are relative to the platform prefix, not to the
    // context, so one `SRC_<GROUP>` works for every platform and the Dockerfile
    // joins it with `TARGETPLATFORM`. That requires the group to produce the
    // same paths everywhere — one target built two ways, the usual case — so
    // disagreement is an error rather than a silently platform-dependent arg.
    let mut by_platform_group: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    // The origins are enumerated from the def, which records every group and
    // its deps, rather than decoded back out of the origin ids.
    for (platform, group, addrs) in &def.platform_contexts {
        let root = req
            .sandbox_dir
            .join(format!("exec_{}_{group}", platform_segment(platform)));
        for i in 0..addrs.len() {
            for path in dep_files(req, &platform_ctx_origin(platform, group, i))? {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                by_platform_group
                    .entry(group.clone())
                    .or_default()
                    .entry(platform.clone())
                    .or_default()
                    .push(rel.to_string_lossy().into_owned());
            }
        }
    }
    for (group, addrs) in &def.context {
        for i in 0..addrs.len() {
            for path in dep_files(req, &context_origin(group, i))? {
                let rel = path.strip_prefix(context_dir).unwrap_or(&path);
                by_group
                    .entry(group.clone())
                    .or_default()
                    .push(rel.to_string_lossy().into_owned());
            }
        }
    }
    let mut args: BTreeMap<String, String> = by_group
        .into_iter()
        .map(|(group, mut paths)| {
            // Stable order: the arg feeds the build and therefore the image.
            paths.sort();
            (src_arg_name(&group), paths.join(" "))
        })
        .collect();

    let has_platform_groups = !by_platform_group.is_empty();
    for (group, per_platform) in by_platform_group {
        let mut agreed: Option<(String, String)> = None;
        for (platform, mut paths) in per_platform {
            paths.sort();
            let joined = paths.join(" ");
            match &agreed {
                None => agreed = Some((platform, joined)),
                Some((first_platform, first)) if *first != joined => anyhow::bail!(
                    "`context_by_platform` group {group:?} produces {first:?} for \
                     {first_platform} but {joined:?} for {platform}. SRC_{} names one path set \
                     for every platform — split into separate groups, or COPY the literal path.",
                    arg_key_segment(&group)
                ),
                Some(_) => {}
            }
        }
        if let Some((_, joined)) = agreed {
            args.insert(src_arg_name(&group), joined);
        }
    }
    // Only when there is something to select: a target with no per-platform
    // groups should not carry a build arg naming a directory it never staged.
    if has_platform_groups {
        args.insert(
            PLATFORM_CTX_ARG.to_string(),
            PLATFORM_CTX_PREFIX.to_string(),
        );
    }
    Ok(args)
}

/// Resolve each `bases` entry to a `--build-context <name>=oci-layout://<dir>`
/// value. The dep must have materialized an OCI layout *directory* (what
/// `oci_pull(layout = True)` produces) — buildx's `oci-layout://` reads a layout
/// tree, not a tar archive.
fn resolve_named_contexts(
    req: &ManagedRunRequest<'_, '_>,
    def: &DockerBuildDef,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (name, _) in &def.bases {
        let origin = format!("base|{name}");
        let paths = dep_files(req, &origin)?;
        anyhow::ensure!(
            !paths.is_empty(),
            "`bases` entry {name:?} produced no files in the sandbox"
        );
        // A dep's unpack list names *files*, never the directories holding them,
        // so the layout root cannot be found by looking for a directory entry.
        // Locate it by its marker instead: an OCI layout is exactly a tree with
        // an `oci-layout` file at its root, which is also the thing buildx's
        // `oci-layout://` wants pointed at.
        let dir = paths
            .iter()
            .find(|p| p.file_name().is_some_and(|n| n == "oci-layout"))
            .and_then(|p| p.parent())
            .with_context(|| {
                format!(
                    "`bases` entry {name:?} is not an OCI layout directory: no `oci-layout` file \
                     among {} staged path(s), the first being {:?}. Build the base with \
                     `oci_pull(layout = True)` — a plain archive cannot be a build context.",
                    paths.len(),
                    paths.first()
                )
            })?;
        out.insert(
            name.clone(),
            format!("oci-layout://{}", dir.to_string_lossy()),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::testfake::{Sandbox, run_request};
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::provider::TargetSpec;

    /// A fake `docker` that answers the builder probe and, on `buildx build`,
    /// writes the metadata file and the output archive the driver expects.
    const FAKE_DOCKER_OK: &str = r#"
case "$2" in
  inspect) echo "Name: default"; echo "Platforms: linux/arm64, linux/amd64" ;;
  build)
    meta=""; dest=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --metadata-file) meta="$2" ;;
        --output) dest="${2#*dest=}" ;;
      esac
      shift
    done
    [ -n "$meta" ] && printf '{"containerimage.digest":"sha256:deadbeef"}' > "$meta"
    [ -n "$dest" ] && printf 'tar-bytes' > "$dest"
    ;;
esac
exit 0
"#;

    fn parse_req(addr: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr).expect("addr"),
                driver: "oci.docker_build".to_string(),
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

    /// A context dep, so `parse` sees the common shape.
    fn ctx() -> (&'static str, Value) {
        (
            "context",
            Value::List(vec![Value::String(":srcs".to_string())]),
        )
    }

    /// `parse` on a driver wired to a fake docker — the builder probe must not
    /// need a real daemon.
    async fn parse_in(
        sandbox: &Sandbox,
        addr: &str,
        config: HashMap<String, Value>,
    ) -> ParseResponse {
        let bin = sandbox.fake("docker", FAKE_DOCKER_OK);
        Driver::with_binary(bin)
            .parse(parse_req(addr, config), &StdCancellationToken::new())
            .await
            .expect("parse")
    }

    async fn parse_err(sandbox: &Sandbox, addr: &str, config: HashMap<String, Value>) -> String {
        let bin = sandbox.fake("docker", FAKE_DOCKER_OK);
        let err = Driver::with_binary(bin)
            .parse(parse_req(addr, config), &StdCancellationToken::new())
            .await
            .err()
            .expect("parse must fail");
        format!("{err:#}")
    }

    #[test]
    fn builder_platform_takes_the_first_listed() {
        let out = "Name: default\nDriver: docker\nPlatforms: linux/arm64, linux/amd64\n";
        assert_eq!(parse_builder_platform(out).expect("parse"), "linux/arm64");
        let err = parse_builder_platform("Name: default\n").expect_err("no platforms line");
        assert!(format!("{err:#}").contains("Platforms"), "got: {err:#}");
    }

    /// The same machine has several accepted spellings. Carrying them verbatim
    /// meant two cache entries for one image — and, once deps stage by platform,
    /// a directory name a Dockerfile expanding `TARGETPLATFORM` could not find.
    #[test]
    fn platform_spellings_normalize_to_one() {
        for (raw, want) in [
            ("linux/x86_64", "linux/amd64"),
            ("linux/x86-64", "linux/amd64"),
            ("linux/AMD64", "linux/amd64"),
            ("linux/aarch64", "linux/arm64"),
            // containerd treats v8 as arm64's default and drops it.
            ("linux/arm64/v8", "linux/arm64"),
            ("linux/i386", "linux/386"),
            // A real variant is not a default and must survive.
            ("linux/arm/v7", "linux/arm/v7"),
            ("linux/amd64", "linux/amd64"),
            // Unknown but well-formed: heph carries the user's own word rather
            // than guessing, since BuildKit accepts platforms we have not heard of.
            ("linux/riscv64", "linux/riscv64"),
            ("windows/amd64", "windows/amd64"),
        ] {
            assert_eq!(normalize_platform(raw).expect("normalize"), want, "{raw}");
        }
        assert!(
            normalize_platform("linux").is_err(),
            "os alone is not a platform"
        );
    }

    /// Two spellings of one platform must be one cache entry, not two.
    #[tokio::test]
    async fn platform_spelling_does_not_split_the_cache() {
        let sbx = Sandbox::new("app");
        let with = |p: &str| {
            cfg(&[
                ctx(),
                ("platforms", Value::List(vec![Value::String(p.to_string())])),
            ])
        };
        let a = parse_in(&sbx, "//app:img", with("linux/amd64")).await;
        let b = parse_in(&sbx, "//app:img", with("linux/x86_64")).await;
        assert_eq!(
            a.target_def.hash, b.target_def.hash,
            "linux/x86_64 and linux/amd64 are the same platform"
        );
    }

    #[test]
    fn src_arg_names_follow_the_exec_convention() {
        assert_eq!(src_arg_name(""), "SRC");
        assert_eq!(src_arg_name("bin"), "SRC_BIN");
        assert_eq!(src_arg_name("my-group"), "SRC_MY_GROUP");
    }

    fn bare_def() -> DockerBuildDef {
        DockerBuildDef {
            dockerfile: DockerfileSource::Path("app/Dockerfile".to_string()),
            out: "app/img.tar".to_string(),
            digest_out: "app/img.digest".to_string(),
            format: ImageFormat::Oci,
            build_args: BTreeMap::new(),
            stage: None,
            platforms: vec![],
            builder: None,
            secrets: vec![],
            ssh: vec![],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![],
            cache_to: vec![],
        }
    }

    fn def_hash(def: &DockerBuildDef) -> u64 {
        let mut h = Xxh3Default::new();
        def.hash(&mut h);
        h.finish()
    }

    /// Which target fills which named slot must reach the key, and only the def
    /// hash can carry it.
    ///
    /// `hashin` folds a *sorted, unlabeled multiset* of dep hashouts
    /// (`engine/meta.rs`) — no origin_id, no address — and `inputs_result_meta`
    /// folds every output group a dep has regardless of the `|group` selector on
    /// the ref. So every swap below leaves `hashin` byte-identical while
    /// changing what the build sees: the `SRC_*` args point at different files,
    /// or a `FROM` resolves to a different image.
    #[test]
    fn swapping_targets_between_named_slots_changes_the_key() {
        let base = bare_def();

        let mut xy = base.clone();
        xy.context = vec![
            ("a".to_string(), vec!["//app:x".to_string()]),
            ("b".to_string(), vec!["//app:y".to_string()]),
        ];
        let mut yx = base.clone();
        yx.context = vec![
            ("a".to_string(), vec!["//app:y".to_string()]),
            ("b".to_string(), vec!["//app:x".to_string()]),
        ];
        assert_ne!(
            def_hash(&xy),
            def_hash(&yx),
            "SRC_A and SRC_B would name each other's files"
        );

        let mut b1 = base.clone();
        b1.bases = vec![
            ("base".to_string(), "//app:alpine".to_string()),
            ("tools".to_string(), "//app:ubuntu".to_string()),
        ];
        let mut b2 = base.clone();
        b2.bases = vec![
            ("base".to_string(), "//app:ubuntu".to_string()),
            ("tools".to_string(), "//app:alpine".to_string()),
        ];
        assert_ne!(
            def_hash(&b1),
            def_hash(&b2),
            "`FROM base` would resolve to the other image"
        );

        let mut p1 = base.clone();
        p1.platform_contexts = vec![
            (
                "linux/amd64".to_string(),
                "bin".to_string(),
                vec!["//cmd:x".to_string()],
            ),
            (
                "linux/arm64".to_string(),
                "bin".to_string(),
                vec!["//cmd:y".to_string()],
            ),
        ];
        let mut p2 = base.clone();
        p2.platform_contexts = vec![
            (
                "linux/amd64".to_string(),
                "bin".to_string(),
                vec!["//cmd:y".to_string()],
            ),
            (
                "linux/arm64".to_string(),
                "bin".to_string(),
                vec!["//cmd:x".to_string()],
            ),
        ];
        assert_ne!(
            def_hash(&p1),
            def_hash(&p2),
            "the amd64 leg would stage the arm64 binary"
        );

        // The output-group selector reaches no other part of the key either:
        // `inputs_result_meta` folds every group the dep has.
        let mut rel = base.clone();
        rel.context = vec![("a".to_string(), vec!["//app:bin|release".to_string()])];
        let mut dbg = base.clone();
        dbg.context = vec![("a".to_string(), vec!["//app:bin|debug".to_string()])];
        assert_ne!(def_hash(&rel), def_hash(&dbg));
    }

    /// The build command carries the format, dockerfile, output dest, metadata
    /// file, sorted build args and cache refs, ending in the context dir.
    #[test]
    fn build_argv_assembles_expected_command() {
        let def = DockerBuildDef {
            dockerfile: DockerfileSource::Path("app/Dockerfile".to_string()),
            out: "app/img.tar".to_string(),
            digest_out: "app/img.digest".to_string(),
            format: ImageFormat::Oci,
            build_args: BTreeMap::from([
                ("B".to_string(), Deferred::new("2")),
                ("A".to_string(), Deferred::new("1")),
            ]),
            stage: Some(Deferred::new("runtime")),
            platforms: vec!["linux/amd64".to_string(), "linux/arm64".to_string()],
            builder: None,
            secrets: vec!["id=token,env=TOKEN".to_string()],
            ssh: vec!["default".to_string()],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![Deferred::new("type=registry,ref=reg/app:cache")],
            cache_to: vec![Deferred::new("type=inline")],
        };
        let argv = build_argv(
            "docker",
            &def,
            &BuildValues::literal(&def),
            Path::new("/sbx/ws"),
            Path::new("/sbx/ws/app/Dockerfile"),
            Path::new("/sbx/ws/app/img.tar"),
            Path::new("/sbx/meta.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
        );

        assert_eq!(argv[0..3], ["docker", "buildx", "build"]);
        let joined = argv.join(" ");
        assert!(joined.contains("--output type=oci,dest=/sbx/ws/app/img.tar"));
        assert!(joined.contains("--file /sbx/ws/app/Dockerfile"));
        assert!(joined.contains("--metadata-file /sbx/meta.json"));
        assert!(joined.contains("--target runtime"));
        assert!(joined.contains("--platform linux/amd64,linux/arm64"));
        let a = argv.iter().position(|x| x == "A=1").expect("A");
        let b = argv.iter().position(|x| x == "B=2").expect("B");
        assert!(a < b, "build args must be sorted: {argv:?}");
        assert!(joined.contains("--secret id=token,env=TOKEN"), "{joined}");
        assert!(joined.contains("--ssh default"), "{joined}");
        assert!(joined.contains("--cache-from type=registry,ref=reg/app:cache"));
        assert!(joined.contains("--cache-to type=inline"));
        // The context dir is the last arg, and it is the workspace root.
        assert_eq!(argv.last().expect("last"), "/sbx/ws");
    }

    /// With no explicit `platforms`, the argv states the platform the hash
    /// promised rather than letting the builder pick again at run time.
    #[test]
    fn build_argv_passes_the_resolved_builder_platform() {
        let def = DockerBuildDef {
            dockerfile: DockerfileSource::Path("Dockerfile".to_string()),
            out: "img.tar".to_string(),
            digest_out: "img.digest".to_string(),
            format: ImageFormat::Oci,
            build_args: BTreeMap::new(),
            stage: None,
            platforms: vec![],
            builder: None,
            secrets: vec![],
            ssh: vec![],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![],
            cache_to: vec![],
        };
        let argv = build_argv(
            "docker",
            &def,
            &BuildValues::literal(&def),
            Path::new("/c"),
            Path::new("/c/Dockerfile"),
            Path::new("/c/img.tar"),
            Path::new("/m.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some("linux/arm64"),
        );
        assert!(argv.join(" ").contains("--platform linux/arm64"));
    }

    #[test]
    fn build_argv_wires_named_contexts_and_src_args() {
        let def = DockerBuildDef {
            dockerfile: DockerfileSource::Path("Dockerfile".to_string()),
            out: "img.tar".to_string(),
            digest_out: "img.digest".to_string(),
            format: ImageFormat::Oci,
            build_args: BTreeMap::new(),
            stage: None,
            platforms: vec!["linux/amd64".to_string()],
            builder: None,
            secrets: vec![],
            ssh: vec![],
            bases: vec![("base".to_string(), "//app:alpine".to_string())],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![],
            cache_to: vec![],
        };
        let contexts = BTreeMap::from([(
            "base".to_string(),
            "oci-layout:///sbx/ws/base/a.oci".to_string(),
        )]);
        let src = BTreeMap::from([("SRC_BIN".to_string(), "cmd/server/bin".to_string())]);
        let argv = build_argv(
            "docker",
            &def,
            &BuildValues::literal(&def),
            Path::new("/sbx/ws"),
            Path::new("/sbx/ws/Dockerfile"),
            Path::new("/sbx/ws/img.tar"),
            Path::new("/m.json"),
            &contexts,
            &src,
            None,
        );
        let joined = argv.join(" ");
        assert!(
            joined.contains("--build-context base=oci-layout:///sbx/ws/base/a.oci"),
            "{joined}"
        );
        assert!(
            joined.contains("--build-arg SRC_BIN=cmd/server/bin"),
            "{joined}"
        );
    }

    #[test]
    fn docker_format_selects_docker_output_type() {
        let def = DockerBuildDef {
            dockerfile: DockerfileSource::Path("Dockerfile".to_string()),
            out: "img.tar".to_string(),
            digest_out: "img.digest".to_string(),
            format: ImageFormat::Docker,
            build_args: BTreeMap::new(),
            stage: None,
            platforms: vec![],
            builder: None,
            secrets: vec![],
            ssh: vec![],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![],
            cache_to: vec![],
        };
        let argv = build_argv(
            "docker",
            &def,
            &BuildValues::literal(&def),
            Path::new("/c"),
            Path::new("/c/Dockerfile"),
            Path::new("/c/img.tar"),
            Path::new("/m.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
        );
        assert!(argv.join(" ").contains("type=docker,dest=/c/img.tar"));
        // `format` selects the exporter and nothing else: the build context is
        // the workspace root for a docker-format image exactly as for an OCI
        // one, so `COPY` paths mean the same thing under both.
        assert_eq!(argv.last().expect("last"), "/c");
    }

    /// Metadata without `containerimage.digest` fails loudly rather than writing
    /// an empty digest output.
    #[test]
    fn parse_metadata_digest_extracts_containerimage_digest() {
        let meta = r#"{"containerimage.digest":"sha256:abc","image.name":"x"}"#;
        assert_eq!(parse_metadata_digest(meta).expect("digest"), "sha256:abc");
        let err = parse_metadata_digest(r#"{"image.name":"x"}"#).expect_err("missing digest");
        assert!(
            format!("{err:#}").contains("containerimage.digest"),
            "got: {err:#}"
        );
    }

    #[tokio::test]
    async fn parse_declares_context_inputs_and_two_outputs() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let ctx_inputs: Vec<&Input> = resp
            .target_def
            .inputs
            .iter()
            .filter(|i| i.origin_id.starts_with("context|"))
            .collect();
        assert_eq!(ctx_inputs.len(), 1);
        assert_eq!(ctx_inputs[0].r#ref.r#ref.format(), "//app:srcs");
        assert!(ctx_inputs[0].hashed);

        let groups: Vec<&str> = resp
            .target_def
            .outputs
            .iter()
            .map(|o| o.group.as_str())
            .collect();
        assert_eq!(groups, ["", "digest"]);
        // Named for the target: two image targets in one package must not
        // declare the same output path.
        assert!(matches!(
            &resp.target_def.outputs[0].paths[0].content,
            Content::FilePath(p) if p == "app/img.tar"
        ));
        assert!(matches!(
            &resp.target_def.outputs[1].paths[0].content,
            Content::FilePath(p) if p == "app/img.digest"
        ));
        let def = resp.target_def.def::<DockerBuildDef>();
        assert_eq!(
            def.dockerfile,
            DockerfileSource::Path("app/Dockerfile".to_string())
        );
        assert_eq!(def.format, ImageFormat::Oci);
    }

    /// Two image targets in one package get distinct output paths, so a consumer
    /// of both does not hit an output collision at sandbox materialization.
    #[tokio::test]
    async fn two_image_targets_in_a_package_do_not_collide() {
        let sbx = Sandbox::new("app");
        let a = parse_in(&sbx, "//app:app", cfg(&[ctx()])).await;
        let b = parse_in(&sbx, "//app:app-debug", cfg(&[ctx()])).await;
        let path = |r: &ParseResponse| match &r.target_def.outputs[0].paths[0].content {
            Content::FilePath(p) => p.clone(),
            other => panic!("expected a file output, got {other}"),
        };
        assert_ne!(path(&a), path(&b));
    }

    /// With no explicit `platforms`, the image depends on the probe target, and
    /// the platform reaches the key as that dep's content hash. Without the dep
    /// an arm64 host and an amd64 host compute the same key for different image
    /// bytes — the remote key carries no arch segment.
    #[tokio::test]
    async fn empty_platforms_depends_on_the_probe() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let probe = resp
            .target_def
            .inputs
            .iter()
            .find(|i| i.origin_id == PLATFORM_ORIGIN)
            .expect("a builder-platform probe input");
        assert_eq!(probe.r#ref.r#ref.format(), "//@heph/oci:platform");
        assert!(probe.hashed, "the probe must feed the key");
        assert!(probe.runtime, "run() reads the platform out of it");
    }

    /// Deps that are not `context` must land outside the build context. Without
    /// an unpack root they materialize at the sandbox ws dir, which is what
    /// buildx is handed as the context — so heph's probe file and a base layout
    /// (hundreds of MB) would both ride into the user's build.
    #[tokio::test]
    async fn non_context_deps_stay_out_of_the_build_context() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "bases",
                    Value::Map(HashMap::from([(
                        "base".to_string(),
                        Value::String(":alpine".to_string()),
                    )])),
                ),
            ]),
        )
        .await;

        for input in &resp.target_def.inputs {
            let in_context = input.origin_id.starts_with("context|");
            let annotated = input.annotations.contains_key("unpack_root");
            assert_eq!(
                annotated, !in_context,
                "{}: a context dep belongs in the context and nothing else does",
                input.origin_id
            );
        }
    }

    /// A named `builder` gets its own probe: two builders answer with two
    /// different default platforms, so they must not share one answer.
    #[tokio::test]
    async fn a_named_builder_probes_its_own_platform() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[ctx(), ("builder", Value::String("multi".to_string()))]),
        )
        .await;
        let probe = resp
            .target_def
            .inputs
            .iter()
            .find(|i| i.origin_id == PLATFORM_ORIGIN)
            .expect("a builder-platform probe input");
        assert_eq!(
            probe.r#ref.r#ref.format(),
            "//@heph/oci:platform@builder=multi"
        );
    }

    /// An explicit `platforms` needs no probe: no dep, and nothing to run.
    #[tokio::test]
    async fn explicit_platforms_skips_the_probe() {
        let sbx = Sandbox::new("app");
        // No fake installed under this name: were `parse` still shelling out,
        // this would fail to spawn rather than pass.
        let d = Driver::with_binary(sbx.dir.path().join("absent-docker").to_string_lossy());
        let resp = d
            .parse(
                parse_req(
                    "//app:img",
                    cfg(&[
                        ctx(),
                        (
                            "platforms",
                            Value::List(vec![Value::String("linux/amd64".to_string())]),
                        ),
                    ]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .expect("explicit platforms must not need the builder");
        assert!(
            !resp
                .target_def
                .inputs
                .iter()
                .any(|i| i.origin_id == PLATFORM_ORIGIN)
        );
    }

    /// `builder` reaches buildx as `--builder`. Without it a multi-platform
    /// build is stuck with whatever builder the shell happens to have selected,
    /// which is exactly what the cleared environment forbids.
    #[test]
    fn build_argv_selects_the_named_builder() {
        let def = DockerBuildDef {
            dockerfile: DockerfileSource::Path("Dockerfile".to_string()),
            out: "img.tar".to_string(),
            digest_out: "img.digest".to_string(),
            format: ImageFormat::Oci,
            build_args: BTreeMap::new(),
            stage: None,
            platforms: vec!["linux/amd64".to_string(), "linux/arm64".to_string()],
            builder: Some("multi".to_string()),
            secrets: vec![],
            ssh: vec![],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec![],
            cache_to: vec![],
        };
        let argv = build_argv(
            "docker",
            &def,
            &BuildValues::literal(&def),
            Path::new("/c"),
            Path::new("/c/Dockerfile"),
            Path::new("/c/img.tar"),
            Path::new("/m.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
        );
        assert!(argv.join(" ").contains("--builder multi"), "{argv:?}");
    }

    /// Two builders can produce different images from the same context — a
    /// different BuildKit, a different default platform, a different layer
    /// cache — so they must not share a cache entry.
    #[tokio::test]
    async fn hash_differs_per_builder() {
        let sbx = Sandbox::new("app");
        let plat = || {
            (
                "platforms",
                Value::List(vec![Value::String("linux/amd64".to_string())]),
            )
        };
        let a = parse_in(&sbx, "//app:img", cfg(&[ctx(), plat()])).await;
        let b = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                plat(),
                ("builder", Value::String("multi".to_string())),
            ]),
        )
        .await;
        assert_ne!(a.target_def.hash, b.target_def.hash);
    }

    fn pbp(entries: &[(&str, &[(&str, &str)])]) -> (&'static str, Value) {
        let map: HashMap<String, Value> = entries
            .iter()
            .map(|(platform, groups)| {
                let inner: HashMap<String, Value> = groups
                    .iter()
                    .map(|(g, addr)| {
                        (
                            (*g).to_string(),
                            Value::List(vec![Value::String((*addr).to_string())]),
                        )
                    })
                    .collect();
                ((*platform).to_string(), Value::Map(inner))
            })
            .collect();
        ("context_by_platform", Value::Map(map))
    }

    fn platforms_of(list: &[&str]) -> (&'static str, Value) {
        (
            "platforms",
            Value::List(
                list.iter()
                    .map(|p| Value::String((*p).to_string()))
                    .collect(),
            ),
        )
    }

    /// Two variants of one target produce the same workspace-relative path, so
    /// they cannot both sit in `context`. Per-platform deps stage under their
    /// own prefix, and the platform is in the origin id so a hash trace names
    /// *the arm64 binary* rather than "a context dep".
    #[tokio::test]
    async fn per_platform_deps_stage_under_their_platform() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                platforms_of(&["linux/amd64", "linux/arm64"]),
                pbp(&[
                    ("linux/amd64", &[("bin", "//cmd/server:bin@v=amd")]),
                    ("linux/arm64", &[("bin", "//cmd/server:bin@v=arm")]),
                ]),
            ]),
        )
        .await;

        for (platform, want_addr) in [
            ("linux/amd64", "//cmd/server:bin@v=amd"),
            ("linux/arm64", "//cmd/server:bin@v=arm"),
        ] {
            let origin = format!("context_by_platform|{}|bin|0", platform_segment(platform));
            let input = resp
                .target_def
                .inputs
                .iter()
                .find(|i| i.origin_id == origin)
                .unwrap_or_else(|| panic!("no input for {platform}"));
            assert_eq!(input.r#ref.r#ref.format(), want_addr);
            assert!(input.hashed, "each platform's dep must feed the key");
            assert_eq!(
                input.annotations.get("unpack_root").map(String::as_str),
                Some(format!("{}_bin", platform_segment(platform)).as_str()),
                "each platform unpacks under its own root, or the two collide"
            );
        }
    }

    /// Adding or removing a platform changes the staged layout buildx sees, so
    /// it must bust the key even when every dep is otherwise identical.
    #[tokio::test]
    async fn the_platform_key_set_is_hashed() {
        let sbx = Sandbox::new("app");
        let one = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                platforms_of(&["linux/amd64"]),
                pbp(&[("linux/amd64", &[("bin", ":b")])]),
            ]),
        )
        .await;
        let two = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                platforms_of(&["linux/amd64", "linux/arm64"]),
                pbp(&[
                    ("linux/amd64", &[("bin", ":b")]),
                    ("linux/arm64", &[("bin", ":b")]),
                ]),
            ]),
        )
        .await;
        assert_ne!(one.target_def.hash, two.target_def.hash);
    }

    /// Silently dropping a platform's deps would remove a binary from an image
    /// with no signal, so every mismatch is a hard parse error naming the fix.
    #[tokio::test]
    async fn per_platform_mismatches_are_parse_errors() {
        let sbx = Sandbox::new("app");

        // A platform in the map that is not being built.
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                platforms_of(&["linux/amd64"]),
                pbp(&[("linux/arm64", &[("bin", ":b")])]),
            ]),
        )
        .await;
        assert!(err.contains("not in `platforms`"), "got: {err}");

        // A platform being built with no deps declared: without this the build
        // fails on one leg of the fan-out, deep in a BuildKit log.
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                platforms_of(&["linux/amd64", "linux/arm64"]),
                pbp(&[("linux/amd64", &[("bin", ":b")])]),
            ]),
        )
        .await;
        assert!(err.contains("no entry for it"), "got: {err}");

        // No explicit platforms: the probe answers at run time, so heph cannot
        // say which key to write.
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[ctx(), pbp(&[("linux/amd64", &[("bin", ":b")])])]),
        )
        .await;
        assert!(
            err.contains("requires an explicit `platforms"),
            "got: {err}"
        );

        // A group name in both maps would export one SRC_ arg twice.
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                (
                    "context",
                    Value::Map(HashMap::from([(
                        "bin".to_string(),
                        Value::List(vec![Value::String(":shared".to_string())]),
                    )])),
                ),
                platforms_of(&["linux/amd64"]),
                pbp(&[("linux/amd64", &[("bin", ":b")])]),
            ]),
        )
        .await;
        assert!(
            err.contains("both `context` and `context_by_platform`"),
            "got: {err}"
        );
    }

    /// Layer-cache refs are build optimizations: changing them must NOT change
    /// the input hash (an unchanged context stays a cache hit).
    #[tokio::test]
    async fn cache_refs_do_not_affect_hash() {
        let sbx = Sandbox::new("app");
        let a = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let b = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "cache_to",
                    Value::List(vec![Value::String("type=inline".to_string())]),
                ),
            ]),
        )
        .await;
        assert_eq!(
            a.target_def.hash, b.target_def.hash,
            "cache_to must not affect the input hash"
        );
    }

    /// Build args, in contrast, DO change the image → different hash.
    #[tokio::test]
    async fn build_args_affect_hash() {
        let sbx = Sandbox::new("app");
        let a = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let b = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "build_args",
                    Value::Map(HashMap::from([(
                        "VERSION".to_string(),
                        Value::String("1.2".to_string()),
                    )])),
                ),
            ]),
        )
        .await;
        assert_ne!(a.target_def.hash, b.target_def.hash);
    }

    /// Reordering `secrets` produces the same image, so it must produce the same
    /// key — otherwise an edit that changes nothing forces a full rebuild.
    #[tokio::test]
    async fn secret_order_does_not_affect_hash() {
        let sbx = Sandbox::new("app");
        let list = |a: &str, b: &str| {
            (
                "secrets",
                Value::List(vec![
                    Value::String(a.to_string()),
                    Value::String(b.to_string()),
                ]),
            )
        };
        let a = parse_in(
            &sbx,
            "//app:img",
            cfg(&[ctx(), list("id=a,env=A", "id=b,env=B")]),
        )
        .await;
        let b = parse_in(
            &sbx,
            "//app:img",
            cfg(&[ctx(), list("id=b,env=B", "id=a,env=A")]),
        )
        .await;
        assert_eq!(a.target_def.hash, b.target_def.hash);
    }

    #[tokio::test]
    async fn parse_defaults_to_local_and_remote_cache() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        assert!(resp.target_def.cache.enabled);
        assert!(resp.target_def.cache.remote_enabled);
    }

    #[tokio::test]
    async fn parse_rejects_unknown_format() {
        let sbx = Sandbox::new("app");
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[ctx(), ("format", Value::String("tarball".to_string()))]),
        )
        .await;
        assert!(err.contains("oci"), "got: {err}");
    }

    /// An absolute Dockerfile is read from outside the sandbox and is not a
    /// declared input, so edits to it could never invalidate the cache.
    #[tokio::test]
    async fn parse_rejects_an_absolute_dockerfile() {
        let sbx = Sandbox::new("app");
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                ("dockerfile", Value::String("/etc/Dockerfile".to_string())),
            ]),
        )
        .await;
        assert!(err.contains("absolute"), "got: {err}");
    }

    /// `src=` reads a host file the docker CLI resolves against its own cwd —
    /// outside the sandbox and outside the hash.
    #[tokio::test]
    async fn parse_rejects_a_secret_with_a_src_source() {
        let sbx = Sandbox::new("app");
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "secrets",
                    Value::List(vec![Value::String("id=npmrc,src=.npmrc".to_string())]),
                ),
            ]),
        )
        .await;
        assert!(err.contains("src="), "got: {err}");
    }

    /// docker would re-split `A=B=C` and take a different pair than written.
    #[tokio::test]
    async fn parse_rejects_a_build_arg_key_containing_eq() {
        let sbx = Sandbox::new("app");
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "build_args",
                    Value::Map(HashMap::from([(
                        "A=B".to_string(),
                        Value::String("C".to_string()),
                    )])),
                ),
            ]),
        )
        .await;
        assert!(err.contains('='), "got: {err}");
    }

    /// A docker-format archive holds one image, never a manifest list.
    #[tokio::test]
    async fn parse_rejects_multi_platform_with_docker_format() {
        let sbx = Sandbox::new("app");
        let err = parse_err(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                ("format", Value::String("docker".to_string())),
                (
                    "platforms",
                    Value::List(vec![
                        Value::String("linux/amd64".to_string()),
                        Value::String("linux/arm64".to_string()),
                    ]),
                ),
            ]),
        )
        .await;
        assert!(err.contains("manifest list"), "got: {err}");
    }

    #[tokio::test]
    async fn parse_bases_declare_one_input_each() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "bases",
                    Value::Map(HashMap::from([(
                        "base".to_string(),
                        Value::String(":alpine".to_string()),
                    )])),
                ),
            ]),
        )
        .await;
        let base = resp
            .target_def
            .inputs
            .iter()
            .find(|i| i.origin_id == "base|base")
            .expect("a base input");
        assert_eq!(base.r#ref.r#ref.format(), "//app:alpine");
        assert!(base.hashed);
    }

    // ---------------------------------------------------------------
    // run(): what the driver actually does with the command it built.
    // ---------------------------------------------------------------

    /// A `bases` dep is staged as the *files* of an OCI layout, never as a
    /// directory entry, so the build context has to be recovered from the
    /// layout's `oci-layout` marker. Resolving it to the first staged path
    /// instead hands buildx a file, and every `FROM <base>` build fails.
    #[tokio::test]
    async fn run_points_a_base_context_at_the_layout_directory() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM base\n").expect("dockerfile");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "bases",
                    Value::Map(HashMap::from([(
                        "base".to_string(),
                        Value::String(":alpine".to_string()),
                    )])),
                ),
            ]),
        )
        .await;

        // What `oci_pull(layout = True)` leaves in the sandbox: a directory of
        // files, listed one per line, with no entry for the directory itself.
        let layout = sbx.pkg.join("alpine.oci");
        std::fs::create_dir_all(layout.join("blobs/sha256")).expect("mkdir layout");
        for f in ["oci-layout", "index.json"] {
            std::fs::write(layout.join(f), "{}").expect("layout file");
        }
        let staged = vec![
            layout.join("blobs/sha256/abc"),
            layout.join("index.json"),
            layout.join("oci-layout"),
        ];
        std::fs::write(&staged[0], "blob").expect("blob");

        let bin = sbx.fake("docker", FAKE_DOCKER_OK);
        let rid = "req".to_string();
        let req = run_request(
            &rid,
            "hashin",
            &resp.target_def,
            &sbx,
            &[("base|base", staged)],
        );
        Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .expect("run");

        let build = sbx
            .calls()
            .into_iter()
            .find(|c| c.contains("buildx build"))
            .expect("a buildx build call");
        assert!(
            build.contains(&format!(
                "--build-context base=oci-layout://{}",
                layout.to_string_lossy()
            )),
            "the base must point at the layout directory, got: {build}"
        );
    }

    /// A base that is not a layout at all (a `docker_build` tar, say) must say so
    /// rather than handing buildx a path it will fail on deep inside.
    #[tokio::test]
    async fn run_rejects_a_base_that_is_not_a_layout() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM base\n").expect("dockerfile");
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "bases",
                    Value::Map(HashMap::from([(
                        "base".to_string(),
                        Value::String(":alpine".to_string()),
                    )])),
                ),
            ]),
        )
        .await;

        let tar = sbx.pkg.join("alpine.tar");
        std::fs::write(&tar, "not a layout").expect("tar");
        let bin = sbx.fake("docker", FAKE_DOCKER_OK);
        let rid = "req".to_string();
        let req = run_request(
            &rid,
            "hashin",
            &resp.target_def,
            &sbx,
            &[("base|base", vec![tar])],
        );
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("a non-layout base must fail");
        assert!(
            format!("{err:#}").contains("layout = True"),
            "the error must name the fix, got: {err:#}"
        );
    }

    /// Drive `run()` end to end against a fake docker: the build is invoked, the
    /// digest is read back out of the metadata file, and it lands in the digest
    /// output.
    #[tokio::test]
    async fn run_builds_and_writes_the_digest_output() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake("docker", FAKE_DOCKER_OK);
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .expect("run");

        let digest = std::fs::read_to_string(sbx.pkg.join("img.digest")).expect("digest file");
        assert_eq!(digest, "sha256:deadbeef");
        assert!(sbx.pkg.join("img.tar").exists(), "archive must be written");

        let build = sbx
            .calls()
            .into_iter()
            .find(|c| c.contains("buildx build"))
            .expect("a buildx build call");
        assert!(build.contains("--metadata-file"), "{build}");
        // The context arg is the workspace root, not the package dir.
        assert!(
            build.ends_with(&sbx.ws.to_string_lossy().into_owned()),
            "{build}"
        );
    }

    /// The builder's progress has to land in the target's `log.txt`: that file is
    /// what the engine collects, what the failure box renders a tail of, and what
    /// `heph log` serves. The live `stdout`/`stderr` sinks are `None` outside an
    /// interactive run, so without this the whole build log goes nowhere.
    #[tokio::test]
    async fn run_writes_the_tool_output_to_the_target_log() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake(
            "docker",
            "case \"$2\" in\n  inspect) echo \"Platforms: linux/amd64\"; exit 0 ;;\nesac\n\
             echo 'to-stdout'\necho '#1 [internal] load build definition' >&2\n\
             meta=\"\"; dest=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --metadata-file) \
             meta=\"$2\";; --output) dest=\"${2#*dest=}\";; esac; shift; done\n\
             printf '{\"containerimage.digest\":\"sha256:deadbeef\"}' > \"$meta\"\n\
             printf 'tar' > \"$dest\"\nexit 0",
        );
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let sandbox_dir = req.sandbox_dir.clone();
        Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .expect("run");

        let log = std::fs::read_to_string(sandbox_dir.join("log.txt")).expect("log.txt");
        assert!(
            log.contains("#1 [internal] load build definition"),
            "the builder's progress (stderr) must reach the log, got: {log:?}"
        );
        assert!(
            log.contains("to-stdout"),
            "the builder's stdout must reach the log too, got: {log:?}"
        );
    }

    /// A non-zero exit is a `ProcessFailed` over the target's log: the BuildKit
    /// message reaches the user as the failure's log tail, the same shape an
    /// `exec` target's failure has — not pasted into the error message, which
    /// printed the whole build progress inline with it.
    #[tokio::test]
    async fn run_failure_carries_the_log_not_the_output() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake(
            "docker",
            "case \"$2\" in inspect) echo 'Platforms: linux/arm64'; exit 0;; esac\n\
             echo 'ERROR: failed to solve: unknown instruction' >&2\nexit 1",
        );
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("a failing build must error");
        let msg = hcore::hmemoizer::chain_message(&err);
        assert!(
            !msg.contains("failed to solve"),
            "output pasted inline: {msg}"
        );
        assert!(!msg.contains(": :"), "an empty frame rendered: {msg}");
        assert!(msg.contains("docker buildx build failed"), "got: {msg}");
        assert_eq!(
            hplugin::error::process_exit(&err),
            Some(hplugin::error::Exit::Code(1)),
            "{msg}"
        );
        let artifact = hplugin::error::failure_log(&err).expect("the failure carries the log");
        assert_eq!(artifact.name, "log.txt");
        let mut log = String::new();
        std::io::Read::read_to_string(
            &mut hcore::hartifactcontent::Content::reader(artifact).expect("open log"),
            &mut log,
        )
        .expect("read log");
        assert!(log.contains("failed to solve"), "log: {log:?}");
    }

    /// A run log writer the test can read while the run still holds it.
    #[derive(Clone, Default)]
    struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
        }
        /// A `'static` handle for a `RunRequest` writer slot.
        fn writer(&self) -> &'static mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin) {
            Box::leak(Box::new(self.clone()))
        }
    }

    impl tokio::io::AsyncWrite for Shared {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Under `log_capture` the build's output reaches the engine's writers while
    /// the builder is still running, and the plugin keeps no `log.txt` of its
    /// own: the engine holds the one copy.
    #[tokio::test]
    async fn log_capture_streams_the_build_live_and_writes_no_file() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let gate = sbx.dir.path().join("gate");
        // The builder prints progress, then blocks until the test has seen that
        // line in the writer: a log written only at exit would hang here.
        let bin = sbx.fake(
            "docker",
            &format!(
                "echo 'status-line'\necho '#1 progress' >&2\n\
                 while [ ! -e '{g}' ]; do sleep 0.01; done\necho '#2 done' >&2\n\
                 meta=\"\"; dest=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --metadata-file) \
                 meta=\"$2\";; --output) dest=\"${{2#*dest=}}\";; esac; shift; done\n\
                 printf '{{\"containerimage.digest\":\"sha256:deadbeef\"}}' > \"$meta\"\n\
                 printf 'tar' > \"$dest\"\nexit 0",
                g = gate.display()
            ),
        );
        let rid = "req".to_string();
        let mut req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let (out, err) = (Shared::default(), Shared::default());
        req.request.log_capture = true;
        req.request.stdout = Some(out.writer());
        req.request.stderr = Some(err.writer());
        let sandbox_dir = req.sandbox_dir.clone();
        let watcher = tokio::spawn({
            let err = err.clone();
            async move {
                while !err.text().contains("#1 progress") {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                std::fs::write(&gate, b"").expect("open gate");
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            Driver::with_binary(bin).run(req, &StdCancellationToken::new()),
        )
        .await
        .expect("the progress line must reach the writer while the build runs")
        .expect("run");
        watcher.await.expect("watcher");
        assert_eq!(err.text(), "#1 progress\n#2 done\n");
        assert_eq!(out.text(), "status-line\n");
        assert!(
            !sandbox_dir.join("log.txt").exists(),
            "no own log under log_capture"
        );
    }

    /// An `inspect`'s stdout is its answer, not its log: it is returned and
    /// never written to the log, on either host. A failure under
    /// `log_capture` names no log path — the engine already has the output.
    #[tokio::test]
    async fn an_inspect_answer_never_reaches_the_log() {
        let sbx = Sandbox::new("app");
        let bin = sbx.fake(
            "docker",
            "echo 'sha256:feedface'\necho 'warning: slow daemon' >&2\n[ \"$1\" = ok ]",
        );
        let ctoken = StdCancellationToken::new();
        let (out, err) = (Shared::default(), Shared::default());
        let mut io = ToolIo::captured(Some(out.writer()), Some(err.writer()));
        let answer = run_tool(
            vec![bin.clone(), "ok".into()],
            &sbx.ws,
            "docker image inspect",
            Streams::STDERR,
            &mut io,
            &ctoken,
        )
        .await
        .expect("inspect");
        assert_eq!(answer, "sha256:feedface\n");

        let failed = run_tool(
            vec![bin.clone(), "fail".into()],
            &sbx.ws,
            "docker image inspect",
            Streams::STDERR,
            &mut io,
            &ctoken,
        )
        .await
        .err()
        .expect("a non-zero exit must error");
        drop(io);
        assert_eq!(out.text(), "", "the answer is data, never the log");
        assert_eq!(err.text(), "warning: slow daemon\n".repeat(2));
        assert!(hplugin::error::failure_log(&failed).is_none(), "{failed:#}");
        assert_eq!(
            hplugin::error::process_exit(&failed),
            Some(hplugin::error::Exit::Code(1))
        );

        // The own-file path keeps the answer out of `log.txt` too.
        let path = sbx.dir.path().join("own-log.txt");
        let mut own = ToolIo::own_file(None, None, path.clone(), None);
        run_tool(
            vec![bin, "ok".into()],
            &sbx.ws,
            "docker image inspect",
            Streams::STDERR,
            &mut own,
            &ctoken,
        )
        .await
        .expect("inspect");
        assert_eq!(
            std::fs::read_to_string(&path).expect("log"),
            "warning: slow daemon\n"
        );
    }

    /// A failure whose stderr is empty takes its tail from stdout. When stdout
    /// is not one of the log streams (an `inspect`'s answer) that tail never
    /// reached the log, so the message is the one place it survives: it is
    /// printed, under `log_capture` as on the own-file path.
    #[tokio::test]
    async fn a_tail_from_a_data_stream_stays_in_the_message() {
        let sbx = Sandbox::new("app");
        let bin = sbx.fake("docker", "echo 'out-tail'\nexit 1");
        let ctoken = StdCancellationToken::new();
        let (out, err) = (Shared::default(), Shared::default());
        let mut io = ToolIo::captured(Some(out.writer()), Some(err.writer()));
        let failed = run_tool(
            vec![bin.clone()],
            &sbx.ws,
            "docker image inspect",
            Streams::STDERR,
            &mut io,
            &ctoken,
        )
        .await
        .err()
        .expect("a non-zero exit must error");
        drop(io);
        assert_eq!(out.text(), "", "the answer is data, never the log");
        assert!(format!("{failed:#}").contains("out-tail"), "{failed:#}");

        let path = sbx.dir.path().join("own-log.txt");
        let mut own = ToolIo::own_file(None, None, path, None);
        let failed = run_tool(
            vec![bin],
            &sbx.ws,
            "docker image inspect",
            Streams::STDERR,
            &mut own,
            &ctoken,
        )
        .await
        .err()
        .expect("a non-zero exit must error");
        assert!(format!("{failed:#}").contains("out-tail"), "{failed:#}");
    }

    /// Run `def` on `driver` under `log_capture`: the run's result, then what
    /// reached the stdout and stderr writers.
    async fn captured_run(
        driver: &dyn ManagedDriver,
        sbx: &Sandbox,
        def: &TargetDef,
    ) -> (anyhow::Result<()>, String, String) {
        let rid = "req".to_string();
        let mut req = run_request(&rid, "hashin", def, sbx, &[]);
        let (out, err) = (Shared::default(), Shared::default());
        req.request.log_capture = true;
        req.request.stdout = Some(out.writer());
        req.request.stderr = Some(err.writer());
        let res = driver
            .run(req, &StdCancellationToken::new())
            .await
            .map(drop);
        (res, out.text(), err.text())
    }

    /// `oci.builder_platform` asks `docker buildx inspect`: its stdout is the
    /// answer written to `platform.txt`, never the log; its stderr is log.
    #[tokio::test]
    async fn the_platform_probe_keeps_its_answer_out_of_the_log() {
        let sbx = Sandbox::new("app");
        let bin = sbx.fake(
            "docker",
            "echo 'Name: default'\necho 'Platforms: linux/arm64'\necho 'booting' >&2",
        );
        let driver = super::super::platform::Driver::with_binary(bin);
        let def = driver
            .parse(
                parse_req("//app:platform", HashMap::new()),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def;
        let (res, out, err) = captured_run(&driver, &sbx, &def).await;
        res.expect("run");
        assert_eq!(out, "", "the probe's answer is data, never the log");
        assert_eq!(err, "booting\n");
        assert_eq!(
            std::fs::read_to_string(sbx.pkg.join("platform.txt")).expect("platform.txt"),
            "linux/arm64"
        );
    }

    /// `oci.runner` asks `docker image inspect` for the image's digest: the
    /// digest reaches the fingerprint, never the log; its stderr is log.
    #[tokio::test]
    async fn the_runner_digest_stays_out_of_the_log() {
        let sbx = Sandbox::new("app");
        let bin = sbx.fake("docker", "echo 'sha256:feedface'\necho 'slow daemon' >&2");
        let driver =
            super::super::runner::Driver::new(sbx.dir.path().join("home")).with_docker_bin(bin);
        let def = driver
            .parse(
                parse_req(
                    "//app:runner",
                    cfg(&[("image", Value::String("img:latest".to_string()))]),
                ),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def;
        let (res, out, err) = captured_run(&driver, &sbx, &def).await;
        res.expect("run");
        assert_eq!(out, "", "the digest is data, never the log");
        assert_eq!(err, "slow daemon\n");
        let doc = std::fs::read_to_string(sbx.pkg.join("runner.json")).expect("runner.json");
        assert!(doc.contains("oci:sha256:feedface"), "{doc}");
    }

    /// On a host without `log_capture`, a credential secret the builder prints
    /// is scrubbed out of the plugin's own `log.txt` by the shared scrubber.
    #[tokio::test]
    async fn own_log_scrubs_credential_secrets() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let secret = "registry-token-0123456789abcdef";
        let bin = sbx.fake(
            "docker",
            &format!(
                "echo 'auth {secret}' >&2\n\
                 meta=\"\"; dest=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --metadata-file) \
                 meta=\"$2\";; --output) dest=\"${{2#*dest=}}\";; esac; shift; done\n\
                 printf '{{\"containerimage.digest\":\"sha256:deadbeef\"}}' > \"$meta\"\n\
                 printf 'tar' > \"$dest\"\nexit 0"
            ),
        );
        let rid = "req".to_string();
        let mut req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        req.request
            .credentials
            .push(hplugin::driver::CredentialMount {
                addr: parse_addr("//auth:registry").expect("addr"),
                env: BTreeMap::new(),
                path_prefix: vec![],
                redact: vec![secret.to_string()],
                netrc: None,
            });
        let sandbox_dir = req.sandbox_dir.clone();
        Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .expect("run");
        let log = std::fs::read_to_string(sandbox_dir.join("log.txt")).expect("log.txt");
        assert_eq!(log, "auth [redacted]\n");
    }

    /// The plain `docker` driver has no file exporters, so a `docker_build` build
    /// on it fails whatever `format` says. BuildKit names the exporter but not
    /// the remedy — the driver has to add it, or the user is left guessing.
    #[tokio::test]
    async fn run_names_the_fix_when_the_builder_has_no_file_exporter() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake(
            "docker",
            "case \"$2\" in\n  inspect) echo \"Platforms: linux/amd64\"; exit 0 ;;\nesac\necho \
             'ERROR: failed to build: OCI exporter is not supported for the docker driver.' \
             >&2\nexit 1",
        );
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("the build must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("docker buildx create"), "got: {msg}");
        assert!(msg.contains("builder ="), "got: {msg}");
        // BuildKit's own message is in the target's log, not pasted into the
        // error: the hint is recognised from the tail the error keeps aside.
        assert!(!msg.contains("exporter is not supported"), "got: {msg}");
    }

    #[tokio::test]
    async fn run_fails_when_metadata_has_no_digest() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake(
            "docker",
            r#"
case "$2" in
  inspect) echo 'Platforms: linux/arm64'; exit 0 ;;
esac
while [ $# -gt 0 ]; do
  case "$1" in
    --metadata-file) printf '{"image.name":"x"}' > "$2" ;;
    --output) printf 'tar' > "${2#*dest=}" ;;
  esac
  shift
done
exit 0
"#,
        );
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("missing digest must fail");
        assert!(
            format!("{err:#}").contains("containerimage.digest"),
            "got: {err:#}"
        );
    }

    /// A missing binary is a routine first-run state (heph does not install
    /// docker), so it must name the tool and the remedy rather than surfacing a
    /// bare ENOENT.
    #[tokio::test]
    async fn run_names_the_missing_tool() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let absent = sbx.dir.path().join("not-installed-docker");
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let err = Driver::with_binary(absent.to_string_lossy())
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("a missing binary must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("not found on PATH"), "got: {msg}");
    }

    /// A missing Dockerfile is caught before a build is attempted, and the error
    /// says how to get one into the context.
    #[tokio::test]
    async fn run_reports_a_missing_dockerfile_without_building() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let bin = sbx.fake("docker", FAKE_DOCKER_OK);
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("no Dockerfile must fail");
        assert!(format!("{err:#}").contains("Dockerfile"), "got: {err:#}");
        assert!(
            !sbx.calls().iter().any(|c| c.contains("buildx build")),
            "no build should have been attempted"
        );
    }

    /// Cancellation kills the child and reports a cancellation, not a failure:
    /// the engine downcasts `CancelledError` and must not record an aborted
    /// target as a genuine failure.
    #[tokio::test]
    async fn run_cancellation_is_reported_as_cancelled() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        let bin = sbx.fake(
            "docker",
            "case \"$2\" in inspect) echo 'Platforms: linux/arm64'; exit 0;; esac\nsleep 30",
        );
        let ctoken = StdCancellationToken::new();
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);

        let cancel = ctoken.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            cancel.cancel();
        });

        let err = Driver::with_binary(bin)
            .run(req, &ctoken)
            .await
            .err()
            .expect("a cancelled build must error");
        assert!(
            hplugin::error::is_cancelled(&err),
            "expected CancelledError, got: {err:#}"
        );
    }

    /// The child runs with a cleared environment: a host variable that would
    /// change the build (`SOURCE_DATE_EPOCH`, `BUILDX_BUILDER`, …) must not
    /// reach it, because none of them are in the cache key.
    #[tokio::test]
    async fn run_clears_the_child_environment() {
        let sbx = Sandbox::new("app");
        std::fs::write(sbx.pkg.join("Dockerfile"), "FROM scratch\n").expect("dockerfile");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;

        // SAFETY: set before the child is spawned, within a single test.
        unsafe { std::env::set_var("BUILDX_BUILDER", "leaky") };
        let bin = sbx.fake(
            "docker",
            r#"
case "$2" in
  inspect) echo 'Platforms: linux/arm64'; exit 0 ;;
esac
printf 'BUILDX_BUILDER=%s\n' "${BUILDX_BUILDER-<unset>}" > "$(dirname "$0")/env.txt"
while [ $# -gt 0 ]; do
  case "$1" in
    --metadata-file) printf '{"containerimage.digest":"sha256:x"}' > "$2" ;;
    --output) printf 'tar' > "${2#*dest=}" ;;
  esac
  shift
done
exit 0
"#,
        );
        let rid = "req".to_string();
        let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
        let out = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await;
        unsafe { std::env::remove_var("BUILDX_BUILDER") };
        out.expect("run");

        let seen = std::fs::read_to_string(sbx.dir.path().join("env.txt")).expect("env.txt");
        assert_eq!(
            seen.trim(),
            "BUILDX_BUILDER=<unset>",
            "an unlisted host variable must not reach the build"
        );
    }

    /// `build_args`, `stage`, `cache_from` and `cache_to`, every one written
    /// as a literal (a `$$` and a `${HOME}` heph does not own among them).
    fn literal_deferrables() -> Vec<(&'static str, Value)> {
        let s = |v: &str| Value::String(v.to_string());
        vec![
            ctx(),
            ("platforms", Value::List(vec![s("linux/amd64")])),
            (
                "build_args",
                Value::Map(HashMap::from([
                    ("VERSION".to_string(), s("1.2")),
                    ("PREFIX".to_string(), s("${HOME}/$$x")),
                ])),
            ),
            ("stage", s("runtime")),
            (
                "cache_from",
                Value::List(vec![s("type=registry,ref=reg.io/app:cache")]),
            ),
            ("cache_to", Value::List(vec![s("type=inline")])),
        ]
    }

    /// A literal in each deferrable field hashes as it did when each was a
    /// plain string: pinned at the commit before they became deferrable, so
    /// an upgrade moves no image's key.
    #[tokio::test]
    async fn literal_deferrables_keep_their_def_hash() {
        let sbx = Sandbox::new("app");
        let parsed = parse_in(&sbx, "//app:img", cfg(&literal_deferrables())).await;
        assert_eq!(
            String::from_utf8(parsed.target_def.hash).expect("utf-8 hash"),
            LITERAL_DEFERRABLES_DEF_HASH
        );
    }

    /// Computed at 5e7708d51, before these fields were deferrable.
    const LITERAL_DEFERRABLES_DEF_HASH: &str = "e6ff480424106454";

    /// `literal_deferrables` with `key` set to `value`.
    fn with(key: &'static str, value: Value) -> HashMap<String, Value> {
        let mut pairs: Vec<_> = literal_deferrables()
            .into_iter()
            .filter(|(k, _)| *k != key)
            .collect();
        pairs.push((key, value));
        cfg(&pairs)
    }

    /// The value shape of each deferrable field, holding `text`.
    fn shaped(key: &str, text: &str) -> Value {
        let s = Value::String(text.to_string());
        match key {
            "stage" => s,
            "build_args" => Value::Map(HashMap::from([("K".to_string(), s)])),
            _ => Value::List(vec![s]),
        }
    }

    const DEFERRABLE_KEYS: [&str; 4] = ["build_args", "stage", "cache_from", "cache_to"];

    /// Each deferrable field takes `${read://…}` beside text; `${src:}` and
    /// `${resource:}` are refused in each, naming it. A build arg's text
    /// moves the def hash; a cache ref's does not (the producer still
    /// reaches the key through the edge the host appends).
    #[tokio::test]
    async fn deferrables_take_reads_and_refuse_sandbox_and_allotment() {
        let sbx = Sandbox::new("app");
        for key in DEFERRABLE_KEYS {
            let a = parse_in(
                &sbx,
                "//app:img",
                with(key, shaped(key, "v${read://app:a}")),
            )
            .await;
            let b = parse_in(
                &sbx,
                "//app:img",
                with(key, shaped(key, "v${read://app:b}")),
            )
            .await;
            assert_eq!(
                a.target_def.hash == b.target_def.hash,
                key.starts_with("cache_"),
                "{key}"
            );
            for (bad, says) in [
                ("${src://app:bin}", "sandbox"),
                ("${resource:cpu}", "allotment"),
            ] {
                let err = parse_err(&sbx, "//app:img", with(key, shaped(key, bad))).await;
                assert!(
                    err.contains(&format!("`{key}")) && err.contains(bad) && err.contains(says),
                    "{key} {bad}: {err}"
                );
            }
        }
    }

    /// `${runtime_read:}` is taken by the cache refs (off the def hash
    /// already), and refused, named, in `stage` and the build args, either of
    /// which can choose what is built.
    #[tokio::test]
    async fn runtime_read_is_refused_where_it_could_select() {
        let sbx = Sandbox::new("app");
        for key in DEFERRABLE_KEYS {
            let config = with(key, shaped(key, "${runtime_read://app:v}"));
            match key {
                "stage" => {
                    let err = parse_err(&sbx, "//app:img", config).await;
                    assert!(
                        err.contains("`stage` holds `${runtime_read://app:v}`")
                            && err.contains("chooses which stage is built")
                            && err.contains("//app:img"),
                        "{err}"
                    );
                }
                "build_args" => {
                    let err = parse_err(&sbx, "//app:img", config).await;
                    assert!(
                        err.contains("`build_args.K` holds `${runtime_read://app:v}`")
                            && err.contains("`FROM alpine@sha256:${D}`")
                            && err.contains("//app:img"),
                        "{err}"
                    );
                }
                _ => {
                    parse_in(&sbx, "//app:img", config).await;
                }
            }
        }
    }

    /// A build arg's key takes no reference: the shared decoder refuses one.
    #[tokio::test]
    async fn a_reference_in_a_build_arg_key_is_refused() {
        let sbx = Sandbox::new("app");
        let config = with(
            "build_args",
            Value::Map(HashMap::from([(
                "${read://app:k}".to_string(),
                Value::String("v".to_string()),
            )])),
        );
        let err = parse_err(&sbx, "//app:img", config).await;
        assert!(err.contains("deferred value reference"), "{err}");
    }

    /// At run each deferrable field is its resolved value, and that is what
    /// reaches the buildx argv; a literal stays its own text.
    #[tokio::test]
    async fn deferrables_resolve_into_the_argv() {
        let sbx = Sandbox::new("app");
        let parsed = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ctx(),
                (
                    "platforms",
                    Value::List(vec![Value::String("linux/amd64".to_string())]),
                ),
                (
                    "build_args",
                    Value::Map(HashMap::from([
                        (
                            "VERSION".to_string(),
                            Value::String("${read://app:v}".to_string()),
                        ),
                        ("LIT".to_string(), Value::String("$$x".to_string())),
                        // Mixed: only the read is replaced.
                        (
                            "HOMED".to_string(),
                            Value::String("${HOME}/${read://x:y}".to_string()),
                        ),
                        (
                            "ESCAPED".to_string(),
                            Value::String("a$$b${read://x:y}".to_string()),
                        ),
                    ])),
                ),
                ("stage", Value::String("${read://app:stage}".to_string())),
                (
                    "cache_from",
                    Value::List(vec![Value::String(
                        "type=registry,ref=${read://infra:reg}/app:cache".to_string(),
                    )]),
                ),
            ]),
        )
        .await;
        let target = parsed.target_def;
        let def = target.def_de::<DockerBuildDef>();
        let id = "r".to_string();
        let mut req = hplugin::driver::RunRequest::new(&id, &target, PathBuf::new());
        // Each raw text as the host renders it: its references substituted,
        // everything else byte for byte.
        let host = |raw: &str| {
            hcore::template::substitute(raw, hcore::template::DEFERRED_KINDS, |r| {
                Ok(match r.raw {
                    "${read://app:v}" => "1.2.3",
                    "${read://app:stage}" => "runtime",
                    "${read://infra:reg}" => "reg.io",
                    "${read://x:y}" => "V",
                    other => panic!("unexpected {other}"),
                }
                .to_string())
            })
            .expect("substitute")
        };
        req.deferred = [
            "${read://app:v}",
            "${read://app:stage}",
            "type=registry,ref=${read://infra:reg}/app:cache",
            "${HOME}/${read://x:y}",
            "a$$b${read://x:y}",
        ]
        .into_iter()
        .map(|k| {
            (
                k.to_string(),
                hplugin::driver::DeferredValue::Ready(host(k)),
            )
        })
        .collect();
        let values = BuildValues::resolve(def, &req).expect("resolve");
        let argv = build_argv(
            "docker",
            def,
            &values,
            Path::new("/c"),
            Path::new("/c/Dockerfile"),
            Path::new("/o.tar"),
            Path::new("/m.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
        )
        .join(" ");
        for want in [
            "--target runtime",
            "--build-arg LIT=$$x",
            "--build-arg VERSION=1.2.3",
            "--build-arg HOMED=${HOME}/V",
            "--build-arg ESCAPED=a$$bV",
            "--cache-from type=registry,ref=reg.io/app:cache",
        ] {
            assert!(argv.contains(want), "{want}: {argv}");
        }
        assert!(!argv.contains("${read"), "an unresolved reference: {argv}");
    }
}
