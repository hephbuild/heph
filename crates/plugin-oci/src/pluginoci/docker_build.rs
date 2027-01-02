//! The `docker_build` driver: builds a container image archive from a Dockerfile
//! and a build context, with `docker buildx`, into a cacheable target output.
//!
//! It is named for what it needs, not for what it makes. It requires a running
//! docker daemon and a buildx builder, it can `RUN` arbitrary commands, and it is
//! not fully hermetic. "What is NOT an input" below lists what can change the
//! image without changing the cache key.
//!
//! One target builds one image, as a single archive file (`oci` or `docker`
//! format). A `digest` output group holds the image digest as plain text, so a
//! downstream target (a deploy manifest, a compose file, an `exec` target that
//! records what was built) can read it without unpacking the archive. `oci_push`
//! and `oci_load` do *not* read it: they consume the archive group.
//!
//! There are two layers of caching:
//!  1. **heph's cache, keyed on the inputs.** The build context files,
//!     Dockerfile, build args, build stage, platforms and base-image contexts
//!     are the target's inputs. When they are unchanged, the image is *not*
//!     rebuilt: the archive comes from the local or remote cache. An image that
//!     is not reproducible (timestamps) does not defeat this, because heph keys
//!     on inputs and serves the same cached archive to every consumer.
//!  2. **BuildKit's layer cache**, when a build does run. `cache_from` and
//!     `cache_to` are passed as `docker buildx --cache-from/--cache-to`
//!     (registry or inline refs). They select where layers may be *reused from*.
//!     They change how long a build takes, and can change the exported layer
//!     digests, but never what the image does, so they are not in the input
//!     hash. On a heph cache hit no build runs and they have no effect.
//!
//! # What is NOT an input
//!
//! The things below can also change the image, and they are deliberately not
//! inputs, like the content of an `http_fetch` without a `sha256`. With each one,
//! two machines can compute the same cache key for different bytes:
//!
//! - **`FROM` base images.** BuildKit resolves them itself, from the network,
//!   against its own content store. `FROM alpine:3.20` is whatever that tag
//!   pointed at when the machine that populated the cache last resolved it.
//!   Pin `FROM` by `@sha256:`, or produce the base with an `oci_pull` target and
//!   reference it through `bases`, which *is* a hashed input.
//! - **Anything `RUN` fetches**, for example with `apt-get`, `curl` or `npm ci`.
//!   These downloads are neither content-addressed nor verified.
//! - **Secret and SSH *values*.** The spec strings are hashed. What the agent or
//!   the environment gives the build is not, and cannot be: it would be written
//!   to the `HEPH_DEBUG_HASH` trace.
//! - **The host `docker` / `buildx` version.** BuildKit changes defaults that are
//!   visible in the output (attestations, compression) between releases. Two
//!   machines on different versions can therefore produce structurally different
//!   archives under one key. heph does not pin this toolchain.
//! - **`.dockerignore`.** heph stages none, so the build sees one only if a
//!   `context` target produces it. An image that heph builds can therefore differ
//!   from the same `docker build` run by hand in the repo.
//!
//! The environment is *not* on this list. Every subprocess runs with a cleared
//! environment and an explicit list of variables that pass through (see
//! [`tool_env`]), so a stray `BUILDX_BUILDER` or `SOURCE_DATE_EPOCH`
//! cannot change the build without changing the key.
//!
//! # The builder
//!
//! The builder is the host's `docker buildx`. Like the network for `http_fetch`,
//! the host must provide it.
//!
//! It must be one that can **write an image archive to a file**. The plain
//! `docker` driver, which a stock Docker Engine selects by default, cannot. It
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
use hexecrunner::machine::table::MAIN_CA_VAR;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, NetworkCheck,
    NetworkCheckRequest, ParseRequest, ParseResponse, TargetAddr,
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
    ImageFormat, basename, dep_files, dep_single_file, is_addr, normalize_platform, only_layout,
    ws_path,
};

/// Where a run's tool output goes: the run's log.
///
/// It is taken from `RunRequest` once and passed to every tool invocation, so a
/// run of several commands writes every child's output to the same log, in
/// order. Under `log_capture` that log is only the engine's writers. An older
/// host does not set `log_capture`. There the log is the target's own `log.txt`
/// in the sandbox (appended to, scrubbed of the run's credential secrets) plus
/// the host's live sinks. The failure box shows the tail of that file, and
/// `heph log` serves it.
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
    /// An address is anything that starts with `:` or `//`, e.g. `":dockerfile"`
    /// or `"//base:Dockerfile"`. The target that produces it becomes a dep of
    /// this one, staged and hashed on its own. Use this form when the Dockerfile
    /// is generated, or is in another package: it needs no `context` entry and
    /// no path, and the cache key follows what that target produces.
    ///
    /// ```python
    /// docker_build(name = "img", dockerfile = ":dockerfile", context = [":srcs"])
    /// ```
    ///
    /// A path is relative to the target's package, and names a file some
    /// `context` dep must materialize (a plain checked-in `Dockerfile` comes
    /// from the `fs` provider). A relative path may reach into a sibling package
    /// (`../base/Dockerfile`). Absolute paths are rejected: a host file outside
    /// the sandbox is not a declared input, so its edits would never invalidate
    /// the cache.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    dockerfile: Option<String>,
    /// Build-context dependencies, grouped by name → list of target addresses.
    ///
    /// heph keeps its own deps (the builder-platform probe, `bases` layouts) and
    /// the target's own output archive out of the context.
    /// Every file these targets produce is materialized into the sandbox at its
    /// **workspace-relative** path, and the sandbox workspace root is the
    /// `docker build` context. So a dep from any package is visible, and `COPY`
    /// paths are workspace-relative (`COPY cmd/server/bin /usr/bin/`).
    /// These are hashed inputs: an unchanged context is a cache hit (no rebuild).
    ///
    /// Each group is also exported as a `SRC_<GROUP>` build arg. It holds the
    /// context-relative paths that group produced, so a Dockerfile does not need
    /// to hardcode them:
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
    /// that differs by architecture cannot go in `context`: two variants of one
    /// target produce the same workspace-relative path and collide. Each
    /// platform's deps are staged under their own prefix instead, and the
    /// Dockerfile selects with BuildKit's own `TARGETPLATFORM`:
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
    /// produce the same paths on every platform, as one target built two ways
    /// does. Groups here may not reuse a `context` group name. Every platform in
    /// `platforms` must have an entry, and every entry must be in `platforms`.
    /// `platforms` must be explicit: the builder's default is not known until
    /// the build runs, so heph could not tell you which key to write.
    context_by_platform: HashMap<String, HashMap<String, Vec<String>>>,
    /// Base images, by build-context name → the address of a single target,
    /// usually an `oci_pull`. Passed as `docker buildx --build-context <name>=…`, so the
    /// Dockerfile can `FROM <name>` a base heph produced, instead of a registry
    /// ref BuildKit resolves on its own (which is neither hashed nor sandboxed).
    ///
    /// ```python
    /// bases = {"base": ":alpine"}      # Dockerfile: FROM base
    /// ```
    ///
    /// The name also works as a multi-stage source: `COPY --from=base /x /x`
    /// copies files out of it without a `FROM`.
    ///
    /// The referenced target must expose an OCI **layout directory**, as
    /// `oci_pull(layout = True)` does. For a multi-platform build it must also be
    /// `all_platforms = True`: a layout of one platform has no manifest for the
    /// others, and the build fails on a platform it was not pulled for. These
    /// are hashed inputs, like `context`.
    bases: HashMap<String, Vec<String>>,
    /// Archive format: `oci` (default) or `docker`.
    format: ImageFormat,
    /// `--build-arg` values passed to the build. Hashed (they change the image).
    /// A key may not contain `=`: docker would split it again and silently take a
    /// different name/value pair than the one written here.
    build_args: HashMap<String, String>,
    /// Build a specific stage (`--target`) of a multi-stage Dockerfile, i.e. the
    /// name in `FROM … AS <stage>`. Named `stage` rather than buildx's `target`
    /// because a *target* is something else in heph.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    stage: Option<String>,
    /// Output archive filename, relative to the target's package. Must be a bare
    /// filename. Default `<target name>.tar`, so two image targets in one package
    /// do not declare the same output path.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    out: Option<String>,
    /// Target platforms (`--platform`), e.g. `["linux/amd64", "linux/arm64"]`.
    ///
    /// Left empty, the target depends on `//@heph/oci:platform`, which asks the
    /// builder for its default platform (`docker buildx inspect --bootstrap`).
    /// The answer is in the cache key. Otherwise an arm64 laptop and an amd64 CI
    /// runner would compute the same key for different images, and the remote
    /// cache would serve each an image of the wrong architecture.
    ///
    /// Multi-platform builds need a container-driver builder (see `builder`).
    /// The default daemon builder only builds one platform, and
    /// `format = "docker"` cannot hold a manifest list.
    platforms: Vec<String>,
    /// The buildx builder to build on (`docker buildx --builder`), e.g. a
    /// `docker buildx create --name multi --driver docker-container` instance.
    /// Left unset, buildx's own current builder is used.
    ///
    /// Set it when a multi-platform build fails with "Multi-platform build is not
    /// supported for the docker driver": the default daemon builder cannot
    /// produce a manifest list, a `docker-container` one can.
    ///
    /// ```python
    /// docker_build(name = "img", builder = "multi",
    ///           platforms = ["linux/amd64", "linux/arm64"])
    /// ```
    ///
    /// It is a **hashed input**. Which builder runs decides the platforms, the
    /// BuildKit version and the layer cache behind the image. So it must be
    /// stated in the BUILD file, where it is part of the cache key.
    /// `BUILDX_BUILDER` from the shell that started heph is removed from the
    /// build's environment.
    ///
    /// Only the *name* is hashed. Two machines whose `multi` builders differ
    /// still compute the same key, as they do when their `docker` versions
    /// differ.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    builder: Option<String>,
    /// BuildKit build secrets, as raw `--secret` specs, e.g.
    /// `["id=token,env=TOKEN"]`, consumed in the Dockerfile via
    /// `RUN --mount=type=secret`.
    ///
    /// The **spec string** is hashed. The secret's *value* is not, and cannot be:
    /// it would be written to the `HEPH_DEBUG_HASH` trace. So a Dockerfile whose
    /// output depends on the secret's contents is not hermetic: rotating
    /// `TOKEN` does not invalidate the cache. Prefer secrets that give *access*
    /// (a registry token) over ones that change the *result*.
    ///
    /// `src=` sources are rejected: the docker CLI resolves them against its own
    /// working directory, so the file would be read from outside the sandbox and
    /// would not be a declared input. Use `env=`, or stage the file through
    /// `context`.
    ///
    /// A secret that reads `SSL_CERT_FILE` is rejected when the target runs. heph sets
    /// that variable for docker, and the build could copy the value into the image.
    secrets: Vec<String>,
    /// SSH forwarding, as raw `--ssh` specs, e.g. `["default"]`, consumed via
    /// `RUN --mount=type=ssh`. Hashed as a string, with the same limit as
    /// `secrets`: what the agent gives the build is not part of the key. `src=`
    /// sources are rejected for the same reason.
    ssh: Vec<String>,
    /// BuildKit `--cache-from` refs (registry or inline), e.g.
    /// `["type=registry,ref=reg/img:cache"]`. A build *optimization*, excluded
    /// from the input hash: changing it never invalidates heph's cache.
    cache_from: Vec<String>,
    /// BuildKit `--cache-to` refs, e.g.
    /// `["type=registry,ref=reg/img:cache,mode=max"]` or `["type=inline"]`.
    /// A build optimization, excluded from the input hash.
    cache_to: Vec<String>,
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
    /// [`DOCKERFILE_ORIGIN`]. Its address is not hashed. The key follows the
    /// input's content hash, so two targets that produce identical bytes share
    /// one cache entry.
    Dep,
}

/// Origin id of the `dockerfile = ":target"` dep input.
const DOCKERFILE_ORIGIN: &str = "dockerfile";

/// Origin id of the builder-platform probe dep, present only when `platforms`
/// is empty.
pub(crate) const PLATFORM_ORIGIN: &str = "builder_platform";

/// The build-context subdirectory each platform's `context_by_platform` deps
/// are staged under, exported to the Dockerfile as `CTX_BY_PLATFORM`. It is
/// inside the context because the build must read these, unlike heph's own deps.
const PLATFORM_CTX_PREFIX: &str = ".heph/ctx";

/// Build arg naming [`PLATFORM_CTX_PREFIX`], so a Dockerfile never hardcodes
/// heph's staging layout.
const PLATFORM_CTX_ARG: &str = "CTX_BY_PLATFORM";

/// A platform as a single path/id segment: `linux/arm64` → `linux_arm64`.
///
/// It names the directory the platform's deps unpack in, one segment under the
/// sandbox, so it cannot carry the `/` a platform string has.
fn platform_segment(platform: &str) -> String {
    platform.replace('/', "_")
}

/// Origin id the deps of `group` for `platform` share. They are a set: `SRC_*`
/// lists their files sorted, and a path two targets produce is refused before
/// the run. The platform's length keeps `("a", "b|c")` and `("a|b", "c")` apart.
fn platform_ctx_origin(platform: &str, group: &str) -> String {
    format!("context_by_platform|{}|{platform}|{group}", platform.len())
}

/// Origin id the deps of `context` group `group` share: a set, as above.
fn context_origin(group: &str) -> String {
    format!("context|{group}")
}

/// Origin id of the image `bases` gives the build context `name`.
fn base_origin(name: &str) -> String {
    format!("base|{name}")
}

/// Stage each per-platform dep into the build context under its own platform
/// prefix, by hard link.
///
/// The deps unpack outside the context, in one root per platform and group, so
/// that two variants of one target do not collide on a shared path. But the
/// build must *read* them, so they are linked into
/// `<ws>/.heph/ctx/<platform>/…` here. A link avoids a second copy of files that
/// are already staged, often one large binary per platform.
fn link_platform_contexts(
    req: &ManagedRunRequest<'_, '_>,
    def: &DockerBuildDef,
    context_dir: &Path,
) -> anyhow::Result<()> {
    for (platform, group, _) in &def.platform_contexts {
        let seg = platform_segment(platform);
        let root = req.sandbox_dir.join(format!("exec_{seg}_{group}"));
        let dest_root = context_dir.join(PLATFORM_CTX_PREFIX).join(platform);
        for path in dep_files(req, &platform_ctx_origin(platform, group))? {
            let rel = path.strip_prefix(&root).unwrap_or(&path);
            let dest = dest_root.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("create {parent:?}"))?;
            }
            // Copy when the link cannot be made, for example across filesystems.
            // A file that is already there stays.
            if std::fs::hard_link(&path, &dest).is_err() && !dest.exists() {
                std::fs::copy(&path, &dest)
                    .with_context(|| format!("stage {path:?} into the context at {dest:?}"))?;
            }
        }
    }
    Ok(())
}

/// Unpack root for every dep that must **not** be part of the build context.
///
/// A dep with no `unpack_root` annotation materializes at the sandbox workspace
/// dir, which `run` gives buildx as the build context. That is right for
/// `context` groups and wrong for everything else. With a `COPY . /app`, heph's
/// own files would be in the user's image. A `bases` layout (hundreds of MB)
/// would be sent to BuildKit as context, although it is also read through
/// `--build-context`.
///
/// The probe file exists only when `platforms` is not set. Inside the context,
/// adding `platforms = [...]` would therefore change the contents of the image
/// without an error.
///
/// These deps unpack in `<sandbox>/exec_<root>` instead. Both consumers read
/// absolute paths out of the dep's list file ([`dep_single_file`],
/// [`resolve_named_contexts`]), so they work with any unpack root.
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
    /// Sorted for a stable hash.
    build_args: BTreeMap<String, String>,
    stage: Option<String>,
    /// Platforms in their normalized spelling. Empty means the builder's
    /// default. The run reads that from the probe dep ([`PLATFORM_ORIGIN`]), and
    /// the cache key holds it as that dep's content hash.
    platforms: Vec<String>,
    /// The buildx builder (`--builder`), as written by the user. `None` means
    /// buildx's current builder.
    builder: Option<String>,
    /// Sorted before hashing: `--secret a --secret b` and `--secret b --secret a`
    /// produce the same image, so they must produce the same key.
    secrets: Vec<String>,
    /// Sorted before hashing, as `secrets`.
    ssh: Vec<String>,
    /// `context` as `(group, how many deps it has)`, sorted by group.
    ///
    /// No field says which deps these are: `hashin` binds each one's id (its
    /// group here), selected output group and content (`docs/CACHE_KEYS.md`).
    context: Vec<(String, usize)>,
    /// `context_by_platform` as `(platform, group, how many deps it has)`,
    /// sorted by platform then group. As [`context`](Self::context): a dep's
    /// id holds both the platform and the group, so swapping which platform
    /// gets which target moves the key.
    platform_contexts: Vec<(String, String, usize)>,
    /// Named build contexts (`--build-context <name>=…`) for base images, as
    /// `(name, normalized address)`, sorted by name. The names are hashed; the
    /// address is for the run's errors. An input's id holds the name, so
    /// swapping two bases between their names moves the key.
    bases: Vec<(String, String)>,
    /// Layer-cache sources. NOT hashed (build optimization only).
    cache_from: Vec<String>,
    /// Layer-cache destinations. NOT hashed.
    cache_to: Vec<String>,
}

/// Bump it when a change to the output layout or to the build's arguments makes
/// the same inputs produce something else. It invalidates every cached build.
const DOCKER_BUILD_FORMAT_VERSION: u32 = 6;

impl Hash for DockerBuildDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Every field by name, so a new one is hashed or says why not.
        let Self {
            dockerfile,
            out,
            digest_out,
            format,
            build_args,
            stage,
            platforms,
            builder,
            secrets,
            ssh,
            context,
            platform_contexts,
            bases,
            // Where BuildKit may reuse layers from: it changes how long a build
            // takes and can change the exported layer digests, but never what
            // the image does. Changing one must not invalidate a valid cache
            // entry. On a cache hit no build runs, so neither has an effect.
            cache_from: _,
            cache_to: _,
        } = self;
        DOCKER_BUILD_FORMAT_VERSION.hash(state);
        match dockerfile {
            DockerfileSource::Path(p) => {
                "path".hash(state);
                p.hash(state);
            }
            // The address is not hashed: the dep's own hashout covers what it
            // produced. With the address, a rename that changes nothing would
            // give another key.
            DockerfileSource::Dep => "dep".hash(state),
        }
        out.hash(state);
        digest_out.hash(state);
        format.output_type().hash(state);
        build_args.hash(state);
        stage.hash(state);
        // Not sorted: `--platform a,b` and `--platform b,a` order the manifest
        // list's entries differently.
        platforms.hash(state);
        builder.hash(state);
        secrets.hash(state);
        ssh.hash(state);
        (context.len() as u64).hash(state);
        for (group, deps) in context {
            group.hash(state);
            (*deps as u64).hash(state);
        }
        (bases.len() as u64).hash(state);
        for (name, _addr) in bases {
            name.hash(state);
        }
        (platform_contexts.len() as u64).hash(state);
        for (platform, group, deps) in platform_contexts {
            platform.hash(state);
            group.hash(state);
            (*deps as u64).hash(state);
        }
    }
}

/// Uppercase a context group name into the suffix of its `SRC_*` build arg, by
/// the same rule as `exec`'s `SRC_*` variables.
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
/// inside the sandbox), so they are parameters and not fields of the def.
#[expect(
    clippy::too_many_arguments,
    reason = "pure argv assembly: every parameter is a distinct part of the command line, and \
              bundling them into a struct would only move the same list one level away"
)]
fn build_argv(
    docker_bin: &str,
    def: &DockerBuildDef,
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
    if let Some(stage) = &def.stage {
        argv.push("--target".to_string());
        argv.push(stage.clone());
    }
    // An explicit `platforms` wins. Otherwise the argv states the probe dep's
    // answer, which is what the key hashed. The builder's default can have
    // changed since the probe ran.
    let platform = if def.platforms.is_empty() {
        probed_platform.map(str::to_string)
    } else {
        Some(def.platforms.join(","))
    };
    if let Some(platform) = platform {
        argv.push("--platform".to_string());
        argv.push(platform);
    }
    // A `BTreeMap` iterates in sorted order, so the argv is deterministic.
    for (name, path) in named_contexts {
        argv.push("--build-context".to_string());
        argv.push(format!("{name}={path}"));
    }
    for (k, v) in src_args {
        argv.push("--build-arg".to_string());
        argv.push(format!("{k}={v}"));
    }
    for (k, v) in &def.build_args {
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
    for from in &def.cache_from {
        argv.push("--cache-from".to_string());
        argv.push(from.clone());
    }
    for to in &def.cache_to {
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

/// The `key=value` fields of a `secret`/`ssh` spec. buildx reads a spec as CSV, so a
/// field can be in quotes, and its keys can have any case.
fn spec_fields(spec: &str) -> impl Iterator<Item = (&str, &str)> {
    spec.split([',', '\n', '\r'])
        .filter_map(|field| field.trim().trim_matches('"').split_once('='))
        .map(|(key, value)| (key.trim(), value))
}

/// Reject a `secret`/`ssh` spec whose source is a host file path. The docker CLI
/// resolves `src=` against its own cwd, so the file is read from outside the
/// sandbox and never enters the input hash. A build that depends on it is not
/// reproducible on another machine.
fn ensure_no_src_source(kind: &str, specs: &[String]) -> anyhow::Result<()> {
    for spec in specs {
        let has_src = spec_fields(spec)
            .any(|(key, _)| key.eq_ignore_ascii_case("src") || key.eq_ignore_ascii_case("source"));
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

/// Refuse a `--secret` spec that gives the build the value of [`MAIN_CA_VAR`], on
/// every machine, with or without added CAs. heph sets it for the docker CLI, and
/// buildx gives the build what the variable holds: a path of this machine, which is
/// not in the key.
///
/// A secret without a source takes the variable that has the name of its ID, if it is
/// set. With `type=env`, buildx also takes the variable that `src` names, but
/// [`ensure_no_src_source`] refuses every `src`. See <https://github.com/docker/buildx/blob/master/util/buildflags/secrets.go>
/// and <https://github.com/moby/buildkit/blob/master/session/secrets/secretsprovider/store.go>.
fn ensure_no_ca_variable(secrets: &[String]) -> anyhow::Result<()> {
    for spec in secrets {
        let has = |name: &str, test: fn(&str) -> bool| {
            spec_fields(spec).any(|(key, value)| key.eq_ignore_ascii_case(name) && test(value))
        };
        let is_ca: fn(&str) -> bool = |value| value == MAIN_CA_VAR;
        let by_id = has("id", is_ca) && !has("env", |value| !value.is_empty());
        anyhow::ensure!(
            !has("env", is_ca) && !by_id,
            "`secrets` spec {spec:?} reads the variable `{MAIN_CA_VAR}`, which heph sets for \
             docker to a CA file of this machine. That path is not in the cache key. To give a \
             build a CA file, stage it through `context`."
        );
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

        // Every failure below is a hard parse error that names the fix. Silently
        // dropping a platform's deps would remove a binary from an image without
        // a signal.
        // This check comes before the loop over the entries. With no `platforms`,
        // the loop would say that an entry is not in `platforms`, which is true
        // but does not help.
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

        // An empty `builder` is the same as an unset one.
        let builder = spec.builder.filter(|b| !b.is_empty());

        // Build-context inputs: every file these targets produce lands in the
        // sandbox at its workspace-relative path. The workspace root is the
        // build context, so a dep from any package is reachable.
        let mut inputs: Vec<Input> = Vec::new();

        // `dockerfile = ":target"` is a dep of its own, so the user does not have
        // to list it in `context` too and write the path it is staged at.
        if let Some(r#ref) = dockerfile_ref {
            inputs.push(Input {
                dep_name: String::new(),
                r#ref,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: DOCKERFILE_ORIGIN.to_string(),
                annotations: BTreeMap::new(),
                hashed: true,
                runtime: true,
            });
        }
        // With no explicit `platforms` the builder picks one, and nothing else in
        // the key varies by platform. So this target depends on the probe target,
        // and the probe's content hash puts the answer in the key. Otherwise two
        // hosts with different default platforms would compute the same key for
        // different images. An explicit `platforms` needs no probe and no dep.
        if platforms.is_empty() {
            let probe = super::platform::addr_for(builder.as_deref());
            inputs.push(Input {
                dep_name: String::new(),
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
        // that two variants of one target do not collide on a shared path.
        let mut platform_contexts: Vec<(String, String, usize)> = Vec::new();
        for (platform, groups) in &pbp {
            let mut names: Vec<&String> = groups.keys().collect();
            names.sort();
            for group in names {
                let refs = groups.get(group).map_or(&[][..], Vec::as_slice);
                for r in refs {
                    let r#ref = TargetAddr::parse(r, &pkg)?;
                    inputs.push(Input {
                        dep_name: String::new(),
                        r#ref,
                        mode: InputMode::Standard,
                        origin: InputOrigin::Unspecified,
                        // Outside the context: unpacking two variants of one
                        // target at their shared workspace-relative path would
                        // collide. `run` links them into the context under
                        // their platform prefix.
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            format!("{}_{group}", platform_segment(platform)),
                        )]),
                        origin_id: platform_ctx_origin(platform, group),
                        hashed: true,
                        runtime: true,
                    });
                }
                platform_contexts.push((platform.clone(), group.clone(), refs.len()));
            }
        }

        let mut context_groups: Vec<String> = spec.context.keys().cloned().collect();
        // HashMap iteration order varies per process; sort so the def and the
        // input ordering are byte-stable across runs.
        context_groups.sort();
        let mut context: Vec<(String, usize)> = Vec::new();
        for group in &context_groups {
            let refs = spec.context.get(group).map_or(&[][..], Vec::as_slice);
            for r in refs {
                let r#ref = TargetAddr::parse(r, &pkg)?;
                inputs.push(Input {
                    dep_name: String::new(),
                    r#ref,
                    mode: InputMode::Standard,
                    origin: InputOrigin::Unspecified,
                    origin_id: context_origin(group),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                });
            }
            context.push((group.clone(), refs.len()));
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
                dep_name: String::new(),
                r#ref,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: base_origin(name),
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

    /// The daemon or BuildKit pulls the images, and the `RUN` steps have the CAs of
    /// their image. heph knows neither.
    async fn check_network(
        &self,
        _req: NetworkCheckRequest<'_>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        Ok(NetworkCheck::refused(
            "docker makes the connections of this build, with CAs that heph does not know. Run \
             the check without the target to see which CA signed the certificate",
        ))
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<DockerBuildDef>().clone();
        ensure_no_ca_variable(&def.secrets)?;
        let pkg_dir = req.sandbox_pkg_dir.clone();
        // The build context root is the sandbox *workspace* dir, not the package
        // dir. A `context` dep from another package materializes at its own
        // workspace-relative path, and a context rooted at the package would not
        // see it. Dockerfile `COPY` paths are therefore workspace-relative.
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

        // `parse` declared both of these in the package dir, so the engine
        // collects them from there.
        let out_name = basename(&def.out)?;
        let final_tar = pkg_dir.join(out_name);
        let digest_path = pkg_dir.join(basename(&def.digest_out)?);

        // The build writes the archive *outside* the workspace dir, and it is
        // moved into place below. The workspace dir is the build context. An
        // archive written there would be inside the context that produces it: a
        // wildcard `COPY` would copy the unfinished image into the image, and
        // BuildKit would walk a tree that the build still writes to. The
        // metadata file is outside for the same reason.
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
        let argv = build_argv(
            &self.docker_bin,
            &def,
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
            req.request.ca_bundle.as_deref(),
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
/// BuildKit's own message stays in the target's log, and the failure box shows
/// it. This adds the remedy for failures whose fix is in the BUILD file or in
/// the builder, not in the Dockerfile.
fn build_error_hint(e: anyhow::Error, def: &DockerBuildDef, addr: &str) -> anyhow::Error {
    let text = failure_text(&e);

    // The `docker` driver (a plain daemon builder without the containerd image
    // store) has no file exporters: it can only load or push into the daemon.
    // `docker_build` always writes an archive, so on such a builder *every* build
    // fails, whatever `format` says. BuildKit's message names the exporter but
    // does not say how to get one.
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
    // Only a multi-platform build fails in these two ways: the builder does not
    // support it, or a base of one platform has no manifest for the others.
    // BuildKit's error explains neither.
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
/// stray `BUILDX_BUILDER` or `SOURCE_DATE_EPOCH` cannot change the image without
/// changing the cache key.
///
/// What is passed and why:
/// - `PATH`: finds the `docker` binary and the credential helpers it execs
///   (`docker-credential-*`).
/// - `HOME`, `DOCKER_CONFIG`, `REGISTRY_AUTH_FILE`, `XDG_RUNTIME_DIR`: locate
///   the registry credentials. They decide whether a pull or push is permitted,
///   never what the resulting bytes are, so they are not hashed.
/// - `DOCKER_HOST`, `DOCKER_CONTEXT`: which daemon to talk to. They are not
///   hashed here: what matters for the artifact is the platform the selected
///   builder produces, not its address. That platform is in the key, from
///   `platforms` or from the probe target, which hashes both variables.
/// - TLS and proxy variables: needed on hosts behind a TLS-intercepting proxy or
///   with a non-default CA bundle. `plugin-nix` passes them too. They reach only the
///   docker CLI: a daemon or a BuildKit container pulls with its own CAs.
///
/// `ca_bundle` replaces the host's [`MAIN_CA_VAR`]. heph's file also has the CAs of
/// the host's file.
///
/// NOT passed: `BUILDX_BUILDER`, `BUILDKIT_HOST`, `DOCKER_DEFAULT_PLATFORM`,
/// `SOURCE_DATE_EPOCH`, `DOCKER_BUILDKIT`. Each changes the output but not the
/// def hash. A user who needs one of these needs a spec field, not an ambient
/// variable. `builder`, which is hashed, replaces `BUILDX_BUILDER`, and
/// `platforms` replaces `DOCKER_DEFAULT_PLATFORM`.
fn tool_env(ca_bundle: Option<&Path>) -> Vec<(OsString, OsString)> {
    let mut out = Vec::new();
    let host_ca = || std::env::var_os(MAIN_CA_VAR);
    if let Some(file) = ca_bundle.map(OsString::from).or_else(host_ca) {
        out.push((MAIN_CA_VAR.into(), file));
    }
    for name in &[
        "PATH",
        "HOME",
        "DOCKER_CONFIG",
        "REGISTRY_AUTH_FILE",
        "XDG_RUNTIME_DIR",
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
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

/// How much of a failed tool's output the error keeps. The run's log holds each
/// log stream whole. The error only needs enough of the end to name the cause,
/// and BuildKit can write megabytes.
const ERR_TAIL_BYTES: usize = 8 * 1024;

/// Holds the last [`ERR_TAIL_BYTES`] bytes of a stream. It is bounded, so a
/// build with much output cannot grow the driver's memory.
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

/// Spawn a host tool, relay its output to the user, and wait for it. The child
/// is killed if the request is cancelled.
///
/// This uses `hproc::proc_exec` and not `std::process::Command` for three
/// reasons:
/// - A cancel interrupts the child, and then kills it with `SIGKILL`. A `docker
///   buildx` left running would keep writing into a sandbox that the cleaner
///   deletes, and would block the shutdown of the runtime until it finished.
/// - The environment is cleared and explicitly repopulated.
/// - The working directory is explicit.
///
/// Only the `streams` that are log reach `io`, as they arrive and in arrival
/// order. A data stream (an `inspect`'s answer) is never the run's log.
///
/// Returns the captured stdout. For every command here that is a short answer or
/// status line: BuildKit writes its megabytes of progress to stderr.
///
/// `ca_bundle` is that of the run. It changes only the environment of the tool, never
/// `argv`: a build argument or a label would be in the image.
pub(crate) async fn run_tool(
    argv: Vec<String>,
    cwd: &Path,
    ca_bundle: Option<&Path>,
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
        env: tool_env(ca_bundle),
        cwd: cwd.to_path_buf(),
        stdin: proc_exec::StdioSpec::Null,
        stdout: proc_exec::StdioSpec::Piped,
        stderr: proc_exec::StdioSpec::Piped,
        // setsid: buildx forks helper processes (and the docker CLI forks
        // credential helpers), and a cancel must signal the whole group.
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

    // `drive` waits for the child in a task of its own. On a cancel that task
    // sends SIGINT, and SIGKILL after a grace period. Once the child exits,
    // `drive` bounds the drain, so a helper that buildx leaves behind with the
    // pipe open cannot keep the run from ending.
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
        // The tool's output is in the target's log, and the failure box shows
        // the end of it, as for an `exec` target. That log is the engine's
        // under `log_capture`, and otherwise the plugin's own `log.txt`,
        // returned as the failure's `Log` artifact. With the output in the
        // message too, BuildKit's progress would be printed twice. The message
        // holds it only when it is in no log: the plugin's own log could not be
        // opened, or the stream is not log (a failed `inspect`'s stdout).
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

/// A host tool exited non-zero. Its output is in the target's log. The tail is
/// kept here, out of the message, so that [`build_error_hint`] can recognise
/// BuildKit's failure and the error does not print the log again.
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

/// Turn the bare `No such file or directory` of a missing tool into an error the
/// reader can act on. heph does not install `docker`, so on a first run it is
/// often missing.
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
    // joins it with `TARGETPLATFORM`. The group must therefore produce the same
    // paths on every platform, as one target built two ways does. Different
    // paths are an error, because one arg cannot hold both.
    let mut by_platform_group: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    // The def records every group, so no id needs to be decoded.
    for (platform, group, _) in &def.platform_contexts {
        let root = req
            .sandbox_dir
            .join(format!("exec_{}_{group}", platform_segment(platform)));
        for path in dep_files(req, &platform_ctx_origin(platform, group))? {
            let rel = path.strip_prefix(&root).unwrap_or(&path);
            by_platform_group
                .entry(group.clone())
                .or_default()
                .entry(platform.clone())
                .or_default()
                .push(rel.to_string_lossy().into_owned());
        }
    }
    for (group, _) in &def.context {
        for path in dep_files(req, &context_origin(group))? {
            let rel = path.strip_prefix(context_dir).unwrap_or(&path);
            by_group
                .entry(group.clone())
                .or_default()
                .push(rel.to_string_lossy().into_owned());
        }
    }
    let mut args: BTreeMap<String, String> = by_group
        .into_iter()
        .map(|(group, mut paths)| {
            // Sorted, because the arg is an input of the build and so of the
            // image.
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
    // A target with no per-platform groups has staged no such directory, so it
    // gets no build arg that names it.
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
/// `oci_pull(layout = True)` produces), because buildx's `oci-layout://` reads a
/// layout tree, not a tar archive.
fn resolve_named_contexts(
    req: &ManagedRunRequest<'_, '_>,
    def: &DockerBuildDef,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (name, dep) in &def.bases {
        let paths = dep_files(req, &base_origin(name))?;
        let attr = format!("`bases` entry {name:?}");
        anyhow::ensure!(!paths.is_empty(), "{attr} produced no files in the sandbox");
        // Not `layout_path`, which also accepts a single archive: buildx only
        // reads a layout tree.
        let dir = only_layout(&paths, &attr, dep)?.with_context(|| {
            format!(
                "{attr} is not an OCI layout directory: no `oci-layout` file among {} staged \
                 path(s), the first being {:?}. Build the base with `oci_pull(layout = True)` — \
                 a plain archive cannot be a build context.",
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
    use super::super::testfake::{Sandbox, assert_refuses_two_layouts, run_request};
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

    /// `parse` on a driver that runs a fake docker, so that no test needs a real
    /// daemon.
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

    /// The same platform has several accepted spellings. Without this, two
    /// spellings give two cache entries for one image, and per-platform deps are
    /// staged in a directory that a Dockerfile's `TARGETPLATFORM` does not name.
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
            // Unknown but well-formed: heph keeps the user's own word, because
            // BuildKit accepts platforms that heph does not know.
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

    /// `{name: [target]}`, as `context` and `bases` take it.
    fn named(entries: &[(&str, &str)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(name, target)| {
                    (
                        (*name).to_string(),
                        Value::List(vec![Value::String((*target).to_string())]),
                    )
                })
                .collect(),
        )
    }

    /// A build of two `context` groups, two `bases`, one per-platform group
    /// and a `dockerfile` target, by the targets that fill them.
    async fn built_from(
        dockerfile: &str,
        [ctx_a, ctx_b]: [&str; 2],
        [base, tools]: [&str; 2],
        [amd, arm]: [&str; 2],
    ) -> TargetDef {
        parse_in(
            &Sandbox::new("app"),
            "//app:img",
            cfg(&[
                ("dockerfile", Value::String(dockerfile.to_string())),
                ("context", named(&[("a", ctx_a), ("b", ctx_b)])),
                ("bases", named(&[("base", base), ("tools", tools)])),
                platforms_of(&["linux/amd64", "linux/arm64"]),
                pbp(&[
                    ("linux/amd64", &[("bin", amd)]),
                    ("linux/arm64", &[("bin", arm)]),
                ]),
            ]),
        )
        .await
        .target_def
    }

    /// Renaming a dep, or moving it to another package, keeps the def hash.
    /// Changing a name the consumer gives, or how many deps it holds, moves it.
    #[tokio::test]
    async fn the_deps_stay_out_of_the_hash() {
        let build = built_from(":df", [":x", ":y"], [":p", ":q"], [":amd", ":arm"]).await;
        let renamed = built_from(
            "//other:df",
            [":renamed", "//other:y"],
            ["//other:p", ":r"],
            ["//other:amd", ":z"],
        )
        .await;
        assert_eq!(build.hash, renamed.hash);

        let mut def = bare_def();
        def.context = vec![("a".to_string(), 1)];
        def.bases = vec![("base".to_string(), "//app:p".to_string())];
        def.platform_contexts = vec![("linux/amd64".to_string(), "bin".to_string(), 1)];
        for mutate in [
            (|d: &mut DockerBuildDef| d.context[0].0 = "z".to_string()) as fn(&mut _),
            |d| d.context[0].1 = 2,
            |d| d.bases[0].0 = "z".to_string(),
            |d| d.platform_contexts[0].0 = "linux/arm64".to_string(),
            |d| d.platform_contexts[0].1 = "z".to_string(),
            |d| d.platform_contexts[0].2 = 2,
        ] {
            let mut other = def.clone();
            mutate(&mut other);
            assert_ne!(def_hash(&def), def_hash(&other));
        }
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
                ("B".to_string(), "2".to_string()),
                ("A".to_string(), "1".to_string()),
            ]),
            stage: Some("runtime".to_string()),
            platforms: vec!["linux/amd64".to_string(), "linux/arm64".to_string()],
            builder: None,
            secrets: vec!["id=token,env=TOKEN".to_string()],
            ssh: vec!["default".to_string()],
            bases: vec![],
            context: vec![],
            platform_contexts: vec![],
            cache_from: vec!["type=registry,ref=reg/app:cache".to_string()],
            cache_to: vec!["type=inline".to_string()],
        };
        let argv = build_argv(
            "docker",
            &def,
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

    /// With no explicit `platforms`, the argv states the platform that was
    /// hashed. Without this, the builder would pick again at run time.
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
            Path::new("/c"),
            Path::new("/c/Dockerfile"),
            Path::new("/c/img.tar"),
            Path::new("/m.json"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
        );
        assert!(argv.join(" ").contains("type=docker,dest=/c/img.tar"));
        // `format` only selects the exporter. The build context is the workspace
        // root for both formats, so `COPY` paths mean the same under both.
        assert_eq!(argv.last().expect("last"), "/c");
    }

    /// Metadata without `containerimage.digest` is an error, not an empty digest
    /// output.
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
    /// the platform reaches the key as that dep's content hash. Without the dep,
    /// an arm64 host and an amd64 host compute the same key for different image
    /// bytes, because the remote key has no segment for the architecture.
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

    /// Deps that are not `context` must be staged outside the build context.
    /// Without an unpack root they materialize at the sandbox workspace dir,
    /// which buildx gets as the context. heph's probe file and a base layout
    /// (hundreds of MB) would then both be sent to the user's build.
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
        // No fake is installed under this name, so a `parse` that ran docker
        // would fail to spawn it.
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

    /// `builder` reaches buildx as `--builder`. Without it, a multi-platform
    /// build can only use buildx's current builder, because the cleared
    /// environment holds no `BUILDX_BUILDER`.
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

    /// Two builders can produce different images from the same context, because
    /// their BuildKit, default platform or layer cache differs. So they must not
    /// share a cache entry.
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

    /// A group's deps are a set, in `context` and for one platform: listed in
    /// another order they give the same ids and the same def hash. Each carries
    /// the group as the name the author gave it, and so does a base.
    #[tokio::test]
    async fn the_order_of_a_context_groups_deps_is_not_in_the_key() {
        let sbx = Sandbox::new("app");
        let list = |addrs: [&str; 2]| {
            Value::List(addrs.iter().map(|a| Value::String(a.to_string())).collect())
        };
        let of = async |addrs: [&str; 2]| {
            let group = |g: &str| Value::Map(HashMap::from([(g.to_string(), list(addrs))]));
            let resp = parse_in(
                &sbx,
                "//app:img",
                cfg(&[
                    ("context", group("lib")),
                    platforms_of(&["linux/arm64"]),
                    (
                        "context_by_platform",
                        Value::Map(HashMap::from([("linux/arm64".to_string(), group("bin"))])),
                    ),
                    (
                        "bases",
                        Value::Map(HashMap::from([(
                            "alpine".to_string(),
                            Value::String(":base".to_string()),
                        )])),
                    ),
                ]),
            )
            .await;
            let inputs: std::collections::BTreeSet<(String, String)> = resp
                .target_def
                .inputs
                .iter()
                .map(|i| (i.r#ref.r#ref.name.to_string(), i.origin_id.clone()))
                .collect();
            (resp.target_def.hash, inputs)
        };

        let (hash, inputs) = of([":a", ":b"]).await;
        assert_eq!((hash, inputs.clone()), of([":b", ":a"]).await);
        let want = [
            ("a", "context_by_platform|11|linux/arm64|bin"),
            ("a", "context|lib"),
            ("b", "context_by_platform|11|linux/arm64|bin"),
            ("b", "context|lib"),
            ("base", "base|alpine"),
        ]
        .map(|(dep, id)| (dep.to_string(), id.to_string()));
        assert_eq!(inputs, want.into());
    }

    /// `|` is legal in a group's name and in a platform, so it cannot be all that
    /// separates them in an id. Two deps under one id are one set: after they
    /// trade their contents, the cache would still serve the old image.
    #[test]
    fn a_platform_and_a_group_make_an_id_of_their_own() {
        assert_ne!(
            platform_ctx_origin("linux/a", "b|c"),
            platform_ctx_origin("linux/a|b", "c")
        );
        assert_ne!(
            platform_ctx_origin("linux/arm/v7", "c"),
            platform_ctx_origin("linux/arm_v7", "c")
        );
    }

    /// `SRC_<GROUP>` lists the paths of the group's deps in sorted order. The key
    /// does not hold the order they were staged in.
    #[tokio::test]
    async fn a_groups_src_arg_is_sorted() {
        let sbx = Sandbox::new("app");
        let group = |g: &str| {
            Value::Map(HashMap::from([(
                g.to_string(),
                Value::List(vec![Value::String(":x".to_string())]),
            )]))
        };
        let resp = parse_in(
            &sbx,
            "//app:img",
            cfg(&[
                ("context", group("lib")),
                platforms_of(&["linux/arm64"]),
                (
                    "context_by_platform",
                    Value::Map(HashMap::from([("linux/arm64".to_string(), group("bin"))])),
                ),
            ]),
        )
        .await;
        let platform_root = sbx.dir.path().join("exec_linux_arm64_bin");
        let ctx_id = context_origin("lib");
        let platform_id = platform_ctx_origin("linux/arm64", "bin");
        let rid = "req".to_string();
        let args = |swap: bool| {
            let mut lib = vec![sbx.pkg.join("a"), sbx.pkg.join("b")];
            let mut bin = vec![platform_root.join("app/a"), platform_root.join("app/b")];
            if swap {
                lib.reverse();
                bin.reverse();
            }
            let req = run_request(
                &rid,
                "hashin",
                &resp.target_def,
                &sbx,
                &[(&ctx_id, lib), (&platform_id, bin)],
            );
            resolve_src_args(&req, resp.target_def.def::<DockerBuildDef>(), &sbx.ws)
                .expect("resolve")
        };
        let got = args(false);
        assert_eq!(got.get("SRC_LIB").map(String::as_str), Some("app/a app/b"));
        assert_eq!(got.get("SRC_BIN").map(String::as_str), Some("app/a app/b"));
        assert_eq!(got, args(true));
    }

    /// Two variants of one target produce the same workspace-relative path, so
    /// they cannot both be in `context`. Per-platform deps are staged under their
    /// own prefix. The platform is in the origin id, because trading the deps of
    /// two platforms changes the image.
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
            let origin = platform_ctx_origin(platform, "bin");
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
    /// it must change the key even when every dep is otherwise identical.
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

        // A platform being built with no deps declared. Without this error, the
        // build of that one platform fails, and only BuildKit's log says why.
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

    /// Build args change the image, so they change the hash.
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
    /// key. Otherwise an edit that changes nothing forces a full rebuild.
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

    /// `src=` reads a host file that the docker CLI resolves against its own cwd.
    /// The file is outside the sandbox and not in the hash.
    #[tokio::test]
    async fn parse_rejects_a_secret_with_a_src_source() {
        let sbx = Sandbox::new("app");
        for spec in [
            "id=npmrc,src=.npmrc",
            "id=npmrc,source=.npmrc",
            "id=npmrc,\"src=.npmrc\"",
            // buildx reads the variable here.
            "id=x,type=env,SRC=SSL_CERT_FILE",
        ] {
            let secrets = Value::List(vec![Value::String(spec.to_string())]);
            let err = parse_err(&sbx, "//app:img", cfg(&[ctx(), ("secrets", secrets)])).await;
            assert!(err.contains("`src=` host path"), "{spec}: {err}");
        }
    }

    /// heph sets this variable for the docker CLI, to the path of a file on this
    /// machine. As a secret, a `RUN` step could write that path into the image, which
    /// other machines get from the cache.
    #[tokio::test]
    async fn run_rejects_a_secret_from_the_ca_variable() {
        let sbx = Sandbox::new("app");
        let secrets = |spec: &str| {
            let secrets = Value::List(vec![Value::String(spec.to_string())]);
            cfg(&[ctx(), ("secrets", secrets)])
        };
        for spec in [
            "id=x,env=SSL_CERT_FILE",
            "id=x,type=env,ENV=SSL_CERT_FILE",
            "id=x,\"env=SSL_CERT_FILE\"",
            "id=x,env=SSL_CERT_FILE\n",
            // buildx takes the last of two.
            "id=x,env=TOKEN,env=SSL_CERT_FILE",
            // Without a source, buildx reads the variable that has the name of the ID.
            "id=SSL_CERT_FILE",
            "ID=SSL_CERT_FILE,env=",
        ] {
            let resp = parse_in(&sbx, "//app:img", secrets(spec)).await;
            let rid = "req".to_string();
            let req = run_request(&rid, "hashin", &resp.target_def, &sbx, &[]);
            let err = Driver::with_binary(sbx.fake("docker", FAKE_DOCKER_OK))
                .run(req, &StdCancellationToken::new())
                .await
                .err()
                .expect("run must fail");
            assert!(format!("{err:#}").contains("heph sets"), "{spec}: {err:#}");
        }
        assert!(sbx.calls().is_empty(), "docker ran: {:?}", sbx.calls());
        for spec in ["id=SSL_CERT_FILE,env=TOKEN", "id=x,env=MY_SSL_CERT_FILE"] {
            ensure_no_ca_variable(&[spec.to_string()]).expect(spec);
        }
    }

    /// The default answer would report how heph itself connects.
    #[tokio::test]
    async fn a_docker_build_refuses_a_network_check() {
        let sbx = Sandbox::new("app");
        let resp = parse_in(&sbx, "//app:img", cfg(&[ctx()])).await;
        let req = NetworkCheckRequest::new(&resp.target_def, "/sandbox".into(), "a.b", &[]);
        let driver = Driver::with_binary(sbx.fake("docker", FAKE_DOCKER_OK));
        let ctoken = StdCancellationToken::new();
        let came = driver.check_network(req, &ctoken).await;
        let came = came.expect("an answer");
        assert!(matches!(came, NetworkCheck::Refused { .. }), "{came:?}");
    }

    /// docker would split `A=B=C` again and take a different pair than written.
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
    /// layout's `oci-layout` marker. With the first staged path instead, buildx
    /// would get a file, and every `FROM <base>` build would fail.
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

    /// A `bases` entry may not name a `group` of two images. Building on the one
    /// the group lists first would be wrong: the key does not bind that order,
    /// so after a swap the cache would serve the old build.
    #[tokio::test]
    async fn run_refuses_a_base_with_two_layouts() {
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
                        Value::String(":both".to_string()),
                    )])),
                ),
            ]),
        )
        .await;
        let bin = sbx.fake("docker", FAKE_DOCKER_OK);
        let rid = "req".to_string();
        let staged = sbx.two_layouts();
        let req = run_request(
            &rid,
            "hashin",
            &resp.target_def,
            &sbx,
            &[("base|base", staged)],
        );
        let err = Driver::with_binary(bin)
            .run(req, &StdCancellationToken::new())
            .await
            .err()
            .expect("two layouts must be refused");
        assert_refuses_two_layouts(&format!("{err:#}"), "`bases` entry \"base\"", "//app:both");
    }

    /// A base that is not a layout, such as a `docker_build` tar, is an error that
    /// says so. Without this, buildx gets the path and fails on it with an error
    /// that does not name the cause.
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

    /// `run()` end to end against a fake docker: it invokes the build, reads the
    /// digest from the metadata file, and writes it to the digest output.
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

    /// The builder's progress must be written to the target's `log.txt`. The
    /// engine collects that file, the failure box shows its tail, and `heph log`
    /// serves it. The live `stdout`/`stderr` sinks are `None` outside an
    /// interactive run, so without this the whole build log is lost.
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

    /// A non-zero exit is a `ProcessFailed` with the target's log. BuildKit's
    /// message reaches the user as the tail of that log, as for an `exec` target.
    /// It is not in the error message, which would print the build's progress a
    /// second time.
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
        // line in the writer. With a log written only at exit, this would hang.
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
    /// `log_capture` names no log path, because the engine already has the output.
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
            None,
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
            None,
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
            None,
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
    /// is not one of the log streams (an `inspect`'s answer), that tail is in no
    /// log. So the message prints it, under `log_capture` and with the plugin's
    /// own log file.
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
            None,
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
            None,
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
        let driver = super::super::runner::Driver::new().with_docker_bin(bin);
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
    /// the remedy, so the driver must add it.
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
        // BuildKit's own message is in the target's log, not in the error. The
        // failure is recognised from the tail that the error does not print.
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

    /// heph does not install docker, so on a first run it is often missing. The
    /// error must name the tool and the remedy, not only `ENOENT`.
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

    /// Cancellation kills the child and reports a cancellation, not a failure.
    /// The engine recognises `CancelledError` by a downcast. Without it, the
    /// engine records a cancelled target as failed.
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
}
