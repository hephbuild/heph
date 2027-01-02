//! The OCI/container rules, and the pieces they share.
//!
//! The drivers differ in what they need from the host:
//!
//! - [`image`], [`layer`] and [`index`] assemble target outputs into images
//!   in-process. They need no daemon.
//! - [`docker_build`] builds an image from a **Dockerfile** with
//!   `docker buildx`. It needs a daemon, can `RUN`, and is not fully hermetic
//!   (its module docs list what is deliberately not an input).
//! - [`platform`] probes the buildx builder's default platform, so that
//!   [`docker_build`] can fold it into the cache key. It exists only for that.
//! - [`pull`] and [`push`] speak the OCI distribution protocol in-process (see
//!   [`registry`]). They need no docker, on any host.
//! - [`exists`] and [`tag`] use the same protocol on an image already in a
//!   registry: check that a reference resolves, or point more tags at it.
//! - [`load`] hands an image to a local docker daemon, through the API and not
//!   the CLI.
//! - [`runner`] describes a container that other targets run inside.
//!
//! This module holds the pieces that more than one driver needs: the archive
//! format enum, platform-string handling, and the helpers that read what a dep
//! materialized into the sandbox.

use anyhow::Context as _;
use hdriver_support::driver_managed::{ManagedRunInput, ManagedRunRequest};
use hplugin::driver::TargetAddr;
use std::path::{Path, PathBuf};

pub mod archive;
mod auth;
mod container_network;
pub mod credential;
pub mod docker_build;
mod docker_cli;
pub mod exec_runner;
pub mod exists;
mod gzip;
pub mod image;
pub mod index;
pub mod layer;
pub mod load;
pub mod platform;
pub mod pull;
pub mod push;
pub mod registry;
mod retry;
pub mod runner;
pub mod tag;

/// Every driver the oci plugin exports, each under the local name its
/// `config()` reports. The cdylib exports exactly this list, and in-process
/// tests that register the plugin use it too.
pub fn managed_drivers() -> Vec<Box<dyn hdriver_support::driver_managed::ManagedDriver>> {
    vec![
        // Assembles target outputs into an image. No daemon, no execution.
        Box::new(image::Driver::new()),
        Box::new(layer::Driver::new()),
        // Groups per-platform images into one multi-platform image.
        Box::new(index::Driver::new()),
        // Builds a Dockerfile + context into a cacheable image archive.
        Box::new(docker_build::Driver::new()),
        // Pulls a base image into a cacheable archive (or OCI layout).
        Box::new(pull::Driver::new()),
        // Actions: uncached, because they change a registry or the local daemon.
        Box::new(push::Driver::new()),
        Box::new(load::Driver::new()),
        Box::new(tag::Driver::new()),
        // A check on a registry's current state, so uncached as well.
        Box::new(exists::Driver::new()),
        // Asks buildx which platform it would build by default. Other targets
        // depend on it; a user never names it.
        Box::new(platform::Driver::new()),
        // Describes a container other targets run inside. Its `runner.json`
        // names the builtin `session` runner, which holds the container open
        // for the build and runs targets in it over the agent protocol. So
        // this plugin needs no runner implementation of its own.
        Box::new(runner::Driver::new()),
    ]
}

/// Refuse, at parse, a `${…}` in a registry reference that nothing would
/// substitute, for a driver whose `ref` takes only `${read://…}`.
///
/// The host resolves a `${read://pkg:name}` before the driver runs. Anything
/// else would reach the registry as part of the reference, or fail at run with
/// a parse error that names neither the field nor what it accepts. A `$$` is
/// refused as well: no image reference contains a `$`.
pub(crate) fn check_ref_reads(driver: &str, raw: &str) -> anyhow::Result<()> {
    check_reads(driver, "ref", raw).map(|_| ())
}

/// [`check_ref_reads`] for any field of `driver` that takes only
/// `${read://…}`, named `field` in the error. `true` when `raw` holds one,
/// so its value is known only at run.
pub(crate) fn check_reads(driver: &str, field: &str, raw: &str) -> anyhow::Result<bool> {
    use hcore::template::Piece;
    let mut reads = false;
    for piece in hcore::template::parse(raw).with_context(|| format!("parse `{field}`"))? {
        let bad = match piece {
            Piece::Text(_) => continue,
            Piece::Escape => "$$",
            Piece::Ref(r) => {
                if hcore::template::claims(r.kind, r.arg, &[hcore::template::READ_KIND]) {
                    reads = true;
                    continue;
                }
                refuse_runtime_read(driver, field, &r)?;
                r.raw
            }
        };
        anyhow::bail!(
            "`{field}` holds `{bad}`, which is not something {driver} substitutes: use \
             `${{read://pkg:name}}` for a target's output"
        );
    }
    Ok(reads)
}

/// Refuse a `${runtime_read://…}` in `field`, naming it.
///
/// An image reference or a tag selects what is read or written in a registry,
/// and a runtime read is kept out of the cache key. A hit would serve the
/// result for one reference to a run that names another.
pub(crate) fn refuse_runtime_read(
    driver: &str,
    field: &str,
    r: &hcore::template::Ref<'_>,
) -> anyhow::Result<()> {
    if hcore::template::claims(r.kind, r.arg, &[hcore::template::RUNTIME_READ_KIND]) {
        anyhow::bail!(
            "`{field}` holds `{}`: {driver} refuses `${{runtime_read://…}}`, which is kept out \
             of the cache key, because `{field}` selects what the registry reads or writes. A \
             runtime read is a label, never a selector: use `${{read://pkg:name}}`",
            r.raw
        );
    }
    Ok(())
}

/// The output file holding the reference a registry driver resolved, in the
/// package dir: `<name>.ref`.
pub(crate) fn ref_out_name(target_name: &str) -> String {
    format!("{target_name}.ref")
}

/// The one output of a registry driver: `<name>.ref` in the package dir (see
/// [`ref_out_name`]), collected, not codegen.
pub(crate) fn ref_output(addr: &hmodel::htaddr::Addr) -> hplugin::driver::targetdef::Output {
    use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
    hplugin::driver::targetdef::Output {
        group: String::new(),
        paths: vec![OutPath {
            content: Content::FilePath(ws_path(addr.package.as_str(), &ref_out_name(&addr.name))),
            codegen_tree: CodegenMode::None,
            collect: true,
        }],
    }
}

/// Write `value`, the reference a registry driver resolved, to its
/// [`ref_output`] in the sandbox.
pub(crate) async fn write_ref(req: &ManagedRunRequest<'_, '_>, value: &str) -> anyhow::Result<()> {
    let out = req
        .sandbox_pkg_dir
        .join(ref_out_name(&req.request.target.addr.name));
    tokio::fs::write(&out, value)
        .await
        .with_context(|| format!("write the reference to {out:?}"))
}

/// Archive format an image is built/consumed as: a `format` field's type, so
/// its schema (`"oci" | "docker"`) and its parse are one table.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    crate::htspec::SpecEnum,
)]
pub(crate) enum ImageFormat {
    /// OCI image layout archive (`--output type=oci`). Portable, standard;
    /// pushed and pulled daemonlessly over the registry protocol. The default:
    /// an absent or `None` `format` is this.
    #[default]
    Oci,
    /// Docker-format image archive (`--output type=docker`). Loadable straight
    /// into a docker daemon with `docker load`.
    Docker,
}

impl ImageFormat {
    /// The BuildKit `--output type=` value.
    fn output_type(self) -> &'static str {
        match self {
            ImageFormat::Oci => "oci",
            ImageFormat::Docker => "docker",
        }
    }
}
/// Parse the image ref/id `docker load` printed to stdout, e.g.
/// `Loaded image: alpine:latest` or `Loaded image ID: sha256:abc…`. Takes the
/// last such line (a docker archive may load several).
pub(crate) fn parse_docker_load_ref(stdout: &str) -> anyhow::Result<String> {
    for line in stdout.lines().rev() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Loaded image ID:") {
            return Ok(rest.trim().to_string());
        }
        if let Some(rest) = line.strip_prefix("Loaded image:") {
            return Ok(rest.trim().to_string());
        }
    }
    anyhow::bail!("no `Loaded image` line in docker load output: {stdout:?}")
}

/// Hashes how many deps an option lists, never which: each one's record in
/// the key binds its `origin_id`, its selection and its content
/// (`docs/CACHE_KEYS.md`), so renaming a producer keeps the def hash.
fn hash_dep_count<H: std::hash::Hasher>(deps: &[String], state: &mut H) {
    std::hash::Hash::hash(&(deps.len() as u64), state);
}

/// Pin an image dep to the archive output group (`""`). An explicit group is
/// refused. The only other group on a `docker_build` target (`digest`) is a
/// text file, and the archive reader would fail on it with an error from deep
/// inside the parse.
pub(crate) fn pin_archive_group(
    image_ref: &mut TargetAddr,
    spec_value: &str,
) -> anyhow::Result<()> {
    match image_ref.output.as_deref() {
        None => {
            image_ref.output = Some(String::new());
            Ok(())
        }
        Some("") => Ok(()),
        Some(group) => anyhow::bail!(
            "`image` {spec_value:?} selects output group {group:?}; this driver consumes the \
             image archive, which is the default group. Drop the `|{group}` selector."
        ),
    }
}
/// Pick the image manifest for `platform` out of a layout.
///
/// Goes through [`archive::Layout::manifests`] rather than the top-level index,
/// because a buildx multi-platform image nests one index inside another and
/// records the platform on the *inner* entry.
///
/// The image of a single-image layout is returned without a check, because its
/// index may carry no platform annotation to compare with.
pub(crate) fn select_platform(
    layout: &archive::Layout,
    platform: &str,
) -> anyhow::Result<(oci_client::manifest::OciImageManifest, String)> {
    let manifests = layout.manifests()?;
    anyhow::ensure!(
        !manifests.is_empty(),
        "the image layout holds no manifests; there is nothing to load"
    );
    if manifests.len() == 1 {
        let (m, _, digest) = manifests.into_iter().next().expect("checked non-empty");
        return Ok((m, digest));
    }

    let (os, arch) = split_platform(platform)?;
    let mut available = Vec::new();
    for (manifest, p, digest) in manifests {
        let Some(p) = p else { continue };
        available.push(format!("{}/{}", p.os, p.architecture));
        // The first match wins.
        if is_os_arch(&p, os, arch) {
            return Ok((manifest, digest));
        }
    }
    anyhow::bail!(
        "the image has no {platform} instance (it has: {}). A daemon tag holds one image, so \
         `platform` has to name one the archive actually contains.",
        available.join(", ")
    )
}

/// Whether an attribute value names a target rather than a path.
///
/// Every other target-valued attribute here (`context`, `bases`, `image`)
/// accepts the same two prefixes: `//pkg:name` is absolute, `:name` is in this
/// package. A real path starts with neither.
pub(crate) fn is_addr(value: &str) -> bool {
    value.starts_with("//") || value.starts_with(':')
}

/// Join a package-relative path onto a (possibly empty) package prefix, yielding
/// a workspace-relative path.
pub(crate) fn ws_path(pkg: &str, rel: &str) -> String {
    if pkg.is_empty() {
        rel.to_string()
    } else {
        format!("{pkg}/{rel}")
    }
}

/// The platform a pull or load resolves to when the BUILD file does not name
/// one: Linux on the host's own architecture.
///
/// The OS is always `linux`, not the host's, because container images are Linux
/// images. On macOS, a manifest list has no `darwin` instance, while the
/// daemon's own default is `linux`, from inside its VM. With the host's OS, a
/// pull would fail where the daemon succeeds.
pub(crate) fn default_platform() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("linux/{arch}")
}

/// Normalize a platform string to the spelling BuildKit and containerd use.
///
/// One platform has several accepted spellings: `linux/x86_64` and
/// `linux/amd64`, or `linux/arm64/v8` and `linux/arm64`. The string goes into
/// `--platform`, into the cache key, and into the directory name that
/// `context_by_platform` stages. Without this, two spellings give one image two
/// cache entries, and a Dockerfile that expands `TARGETPLATFORM` does not find
/// the staged directory.
///
/// This is a deliberate subset of containerd's rules: the common aliases and
/// the redundant default variant. An unknown os/arch is lowercased and passed
/// through, not refused, because BuildKit accepts platforms that heph does not
/// know.
pub(crate) fn normalize_platform(platform: &str) -> anyhow::Result<String> {
    let lower = platform.to_ascii_lowercase();
    let (os, arch) = split_platform(&lower)?;
    let variant = lower.splitn(3, '/').nth(2).unwrap_or("");

    let arch = match arch {
        "x86_64" | "x86-64" => "amd64",
        "aarch64" => "arm64",
        "i386" | "i686" | "x86" => "386",
        other => other,
    };
    // containerd treats v8 as arm64's default and drops it. Keeping it would
    // make `linux/arm64` and `linux/arm64/v8` two keys for one CPU.
    let variant = if arch == "arm64" && variant == "v8" {
        ""
    } else {
        variant
    };

    Ok(if variant.is_empty() {
        format!("{os}/{arch}")
    } else {
        format!("{os}/{arch}/{variant}")
    })
}

/// Split `os/arch` into its parts.
pub(crate) fn split_platform(platform: &str) -> anyhow::Result<(&str, &str)> {
    // A platform may carry a variant (`linux/arm/v7`); only os and arch select
    // an instance out of a manifest list.
    let mut parts = platform.splitn(3, '/');
    match (parts.next(), parts.next()) {
        (Some(os), Some(arch)) if !os.is_empty() && !arch.is_empty() => Ok((os, arch)),
        _ => anyhow::bail!("`platform` must look like `os/arch`, got {platform:?}"),
    }
}

/// Whether an index entry's `platform` is the `os`/`arch` pair
/// [`split_platform`] returned. The variant is not compared, for the reason
/// given there. Which match wins when several do is the caller's policy.
pub(crate) fn is_os_arch(platform: &oci_client::manifest::Platform, os: &str, arch: &str) -> bool {
    platform.os.to_string() == os && platform.architecture.to_string() == arch
}

/// All paths a Dep input materialized into the sandbox, read from its list
/// ([`ManagedRunInput::listed_paths`]).
///
/// Call this once per origin the driver declared in `parse`, never once per
/// input. The list covers the whole origin, and a dep that produces several
/// artifacts (a `glob()` or a `group`, one per file) reaches the driver as
/// several inputs with that origin. A call per input would return every file
/// once per artifact.
fn dep_files(req: &ManagedRunRequest<'_, '_>, origin_id: &str) -> anyhow::Result<Vec<PathBuf>> {
    match find_dep_input(req, origin_id) {
        Some(m) => m.listed_paths(),
        None => Ok(Vec::new()),
    }
}

/// Absolute path of the OCI layout a dep materialized: a layout *directory*, or
/// a single archive file. This plugin writes both shapes.
///
/// A dep's list names *files*, never the directories holding them, so the root
/// has no entry of its own. It is found by its marker: an OCI layout has an
/// `oci-layout` file at its root. That root is also the path buildx's
/// `oci-layout://` needs.
///
/// `attr` and `dep` name the BUILD-file attribute and its entry in the error,
/// because both `base` and `images` take this shape.
pub(crate) fn layout_path(
    req: &ManagedRunRequest<'_, '_>,
    origin: &str,
    attr: &str,
    dep: &str,
) -> anyhow::Result<PathBuf> {
    let paths = dep_files(req, origin)?;
    anyhow::ensure!(!paths.is_empty(), "{attr} produced no files in the sandbox");
    if let Some(dir) = only_layout(&paths, attr, dep)? {
        return Ok(dir.to_path_buf());
    }
    if let [only] = paths.as_slice() {
        return Ok(only.clone());
    }
    anyhow::bail!(
        "{attr} is neither an OCI layout directory nor a single archive: no `oci-layout` file \
         among {} staged path(s), the first being {:?}. Produce it with \
         an `oci.pull` target with `layout = True`, an `oci.image` or an `oci.docker_build`.",
        paths.len(),
        paths.first()
    )
}

/// The root of the one OCI layout among the files a dep produced, `None` when
/// it produced none.
///
/// More than one is refused, never resolved by taking the first: the paths
/// follow the order a `group` lists its deps in, which the cache key does not
/// hold, so a swap would keep serving the old image.
pub(crate) fn only_layout<'p>(
    paths: &'p [PathBuf],
    attr: &str,
    dep: &str,
) -> anyhow::Result<Option<&'p Path>> {
    let mut layouts: Vec<&Path> = paths
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "oci-layout"))
        .filter_map(|p| p.parent())
        .collect();
    layouts.sort_unstable();
    layouts.dedup();
    anyhow::ensure!(
        layouts.len() <= 1,
        "{attr}: {dep} produced {} OCI layouts ({}), where one image is expected. Name the \
         target that produces the one you want.",
        layouts.len(),
        layouts
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(layouts.first().copied())
}

/// The Dep input with `origin_id`. Support inputs share their producer's
/// `origin_id`, so the type is checked too: input order is not a contract.
pub(crate) fn dep_input<'r>(
    req: &'r ManagedRunRequest<'_, '_>,
    origin_id: &str,
) -> anyhow::Result<&'r ManagedRunInput> {
    // The origin id is internal, so the error never names it.
    find_dep_input(req, origin_id).context("no such dep input in the sandbox")
}

/// [`dep_input`], `None` when the request has no such input.
fn find_dep_input<'r>(
    req: &'r ManagedRunRequest<'_, '_>,
    origin_id: &str,
) -> Option<&'r ManagedRunInput> {
    req.inputs.iter().find(|m| {
        m.input.origin_id == origin_id
            && matches!(
                m.input.artifact.r#type,
                hplugin::driver::inputartifact::Type::Dep
            )
    })
}

/// Absolute path to the single file a Dep input materialized into the sandbox.
/// Errors unless the dep produced exactly one file.
pub(crate) fn dep_single_file(
    req: &ManagedRunRequest<'_, '_>,
    origin_id: &str,
) -> anyhow::Result<PathBuf> {
    let m = dep_input(req, origin_id)?;
    let producer = &m.input.source_addr;
    let mut paths = m.listed_paths()?.into_iter();
    let first = paths
        .next()
        .with_context(|| format!("dep {} produced no files", producer.format()))?;
    anyhow::ensure!(
        paths.next().is_none(),
        "dep {} produced more than one file; expected exactly one file",
        producer.format()
    );
    Ok(first)
}

fn basename(path: &str) -> anyhow::Result<&std::ffi::OsStr> {
    Path::new(path)
        .file_name()
        .with_context(|| format!("path {path:?} has no file name"))
}
/// Fake-binary scaffolding shared by every driver's `run()` tests.
///
/// A driver assembles a command and interprets its result, so a test has to
/// execute something. These helpers put a shell script in the place of
/// `docker`, record its arguments, and let a test choose its behaviour.
#[cfg(test)]
pub(crate) mod testfake {
    use hdriver_support::driver_managed::{ManagedRunInput, ManagedRunRequest};
    use hplugin::driver::targetdef::TargetDef;
    use hplugin::driver::{RunInput, RunRequest, inputartifact, outputartifact};
    use std::path::PathBuf;

    /// A sandbox laid out the way the managed-driver bridge lays one out.
    pub(crate) struct Sandbox {
        pub dir: tempfile::TempDir,
        pub ws: PathBuf,
        pub pkg: PathBuf,
        /// Where fake binaries append one line per invocation.
        pub log: PathBuf,
    }

    impl Sandbox {
        pub(crate) fn new(package: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let ws = dir.path().join("ws");
            let pkg = if package.is_empty() {
                ws.clone()
            } else {
                ws.join(package)
            };
            std::fs::create_dir_all(&pkg).expect("mkdir pkg");
            let log = dir.path().join("calls.log");
            Sandbox { dir, ws, pkg, log }
        }

        /// Install an executable fake at `name`. `body` runs after the call has
        /// been recorded; `$@` is the argv and `$LOG` the record file.
        ///
        /// The log path is derived from `$0`, not from an environment variable,
        /// because the driver clears the child's environment.
        pub(crate) fn fake(&self, name: &str, body: &str) -> String {
            let path = self.dir.path().join(name);
            let script = format!(
                "#!/bin/sh\nLOG=\"$(dirname \"$0\")/calls.log\"\nprintf '%s' \"{name}\" >> \
                 \"$LOG\"\nfor a in \"$@\"; do printf ' %s' \"$a\" >> \"$LOG\"; done\nprintf \
                 '\\n' >> \"$LOG\"\n{body}\n"
            );
            // Not `fs::write` + `set_permissions`: tests run in parallel, and a
            // sibling test's fork between our create and our exec inherits a
            // writable fd to this file, so the exec fails with `ETXTBSY`.
            // `write_executable` drains those descriptors before returning.
            hcore::fsutil::write_executable(&path, script.as_bytes()).expect("write fake");
            path.to_string_lossy().into_owned()
        }

        /// One entry per invocation, in call order.
        pub(crate) fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Sandbox {
        /// The files two OCI layouts leave in the sandbox, `one.oci`'s first,
        /// as a dep naming a group of two images stages them.
        pub(crate) fn two_layouts(&self) -> Vec<PathBuf> {
            let mut staged = Vec::new();
            for name in ["one.oci", "two.oci"] {
                let layout = self.ws.join("images").join(name);
                std::fs::create_dir_all(&layout).expect("mkdir layout");
                for file in ["index.json", "oci-layout"] {
                    std::fs::write(layout.join(file), "{}").expect("layout file");
                    staged.push(layout.join(file));
                }
            }
            staged
        }
    }

    /// `err` refuses a dep that produced [`Sandbox::two_layouts`], naming the
    /// option `attr`, the dep and both layouts.
    pub(crate) fn assert_refuses_two_layouts(err: &str, attr: &str, dep: &str) {
        for part in [attr, dep, "2 OCI layouts", "one.oci", "two.oci"] {
            assert!(err.contains(part), "must say {part:?}, got: {err}");
        }
    }

    /// What the probe dep that [`run_request`] adds reports. Tests that assert on
    /// `--platform` match this.
    pub(crate) const PROBED_PLATFORM: &str = "linux/arm64";

    /// Build a `ManagedRunRequest` over `sandbox` for `def`, with one Dep input
    /// per (origin_id, materialized paths) pair.
    pub(crate) fn run_request<'a>(
        request_id: &'a String,
        hashin: &'a str,
        def: &'a TargetDef,
        sandbox: &Sandbox,
        deps: &[(&str, Vec<PathBuf>)],
    ) -> ManagedRunRequest<'a, 'static> {
        let list_dir = sandbox.dir.path().join("lists");
        std::fs::create_dir_all(&list_dir).expect("mkdir lists");

        // Every `docker_build` without explicit `platforms` depends on the probe
        // target, so a request cannot run without the probe's output. A test
        // that needs a specific platform passes its own probe dep.
        let mut deps: Vec<(&str, Vec<PathBuf>)> = deps.to_vec();
        if !deps
            .iter()
            .any(|(id, _)| *id == super::docker_build::PLATFORM_ORIGIN)
        {
            let probe = sandbox.dir.path().join("probed-platform.txt");
            std::fs::write(&probe, PROBED_PLATFORM).expect("write probe output");
            deps.push((super::docker_build::PLATFORM_ORIGIN, vec![probe]));
        }

        let mut inputs = Vec::new();
        for (n, (origin_id, paths)) in deps.iter().enumerate() {
            let list_path = list_dir.join(format!("input_{n}.list"));
            let body: String = paths
                .iter()
                .map(|p| format!("{}\n", p.to_string_lossy()))
                .collect();
            std::fs::write(&list_path, body).expect("write list");
            inputs.push(ManagedRunInput {
                input: RunInput {
                    artifact: inputartifact::InputArtifact {
                        r#type: inputartifact::Type::Dep,
                        origin_id: (*origin_id).to_string(),
                        content: std::sync::Arc::new(outputartifact::OutputArtifact {
                            group: String::new(),
                            name: String::new(),
                            r#type: outputartifact::Type::Output,
                            content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                                data: vec![],
                                path: String::new(),
                                x: false,
                            }),
                            hashout: "test".to_string(),
                        }),
                    },
                    hash: Default::default(),
                    origin_id: (*origin_id).to_string(),
                    source_addr: hmodel::htaddr::parse_addr("//test:dep").expect("addr"),
                    filters: vec![],
                    annotations: std::collections::BTreeMap::new(),
                },
                list_path: Some(list_path.into()),
                unpack_root: sandbox.ws.clone(),
                stage: None,
            });
        }

        let mut request = RunRequest::new(request_id, def, sandbox.dir.path());
        request.tree_root_path = sandbox.ws.clone();
        request.hashin = Some(hashin);
        ManagedRunRequest {
            request,
            sandbox_dir: sandbox.dir.path().to_path_buf(),
            sandbox_ws_dir: sandbox.ws.clone(),
            sandbox_pkg_dir: sandbox.pkg.clone(),
            inputs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `format` is written as the BuildKit `--output type=` it selects: the
    /// schema lists exactly those spellings, and each decodes to its format.
    #[test]
    fn image_format_is_spelled_as_its_output_type() {
        use crate::htspec::FromSpecValue;
        let all = [ImageFormat::Oci, ImageFormat::Docker];
        assert_eq!(
            ImageFormat::spec_param_type().literals(),
            all.map(ImageFormat::output_type)
        );
        for f in all {
            let v = hcore::htvalue::Value::String(f.output_type().to_string());
            assert_eq!(ImageFormat::from_spec_value(&v).expect("decodes"), f);
        }
    }

    #[test]
    fn docker_load_ref_prefers_the_last_loaded_line() {
        assert_eq!(
            parse_docker_load_ref("Loaded image: alpine:latest\n").expect("ref"),
            "alpine:latest"
        );
        assert_eq!(
            parse_docker_load_ref("Loaded image ID: sha256:abc123\n").expect("id"),
            "sha256:abc123"
        );
        assert_eq!(
            parse_docker_load_ref("Loaded image: a:1\nLoaded image: b:2\n").expect("last"),
            "b:2"
        );
        assert!(parse_docker_load_ref("nothing here").is_err());
    }

    /// The IO-bound drivers (pull, push, load, uncompressed layer, index,
    /// image) cost 0.1 cpu when the target declares none. A declared `cpu`
    /// replaces it, and neither moves the def hash.
    #[tokio::test]
    async fn io_drivers_default_to_a_tenth_of_a_cpu_unhashed() {
        use hcore::hasync::StdCancellationToken;
        use hcore::htvalue::Value;
        use hdriver_support::driver_managed::ManagedDriver;
        use hplugin::driver::targetdef::TargetDef;
        use hplugin::driver::{ParseRequest, Resources};
        use std::collections::HashMap;
        use std::sync::Arc;

        let s = |v: &str| Value::String(v.to_owned());
        let list = |v: &[&str]| Value::List(v.iter().map(|x| s(x)).collect());
        let pinned =
            "alpine@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let cases: Vec<(&str, Vec<(&str, Value)>)> = vec![
            ("oci.pull", vec![("ref", s(pinned))]),
            (
                "oci.push",
                vec![("image", s(":img")), ("ref", s("reg.io/a:1"))],
            ),
            ("oci.load", vec![("image", s(":img")), ("tag", s("a:dev"))]),
            ("oci.exists", vec![("ref", s("reg.io/a:1"))]),
            (
                "oci.tag",
                vec![("ref", s("reg.io/a:1")), ("tags", list(&["latest"]))],
            ),
            (
                "oci.layer",
                // Uncompressed: a gzipped layer advertises a whole CPU (see
                // `layer::a_compressed_layer_reserves_a_cpu`).
                vec![
                    ("srcs", list(&[":bin"])),
                    ("prefix", s("/usr/bin")),
                    ("compress", Value::Bool(false)),
                ],
            ),
            ("oci.index", vec![("images", list(&[":amd64"]))]),
            (
                "oci.image",
                vec![("base", s(":base")), ("platforms", list(&["linux/amd64"]))],
            ),
        ];
        for (driver, base) in cases {
            let parse = |declared: Option<Value>| {
                let mut config: HashMap<String, Value> = base
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect();
                if let Some(r) = declared {
                    config.insert("resources".to_owned(), r);
                }
                let req = ParseRequest {
                    request_id: "test".to_owned(),
                    target_spec: Arc::new(hplugin::provider::TargetSpec {
                        addr: hmodel::htaddr::parse_addr("//app:t").expect("addr"),
                        driver: driver.to_owned(),
                        config,
                        ..Default::default()
                    }),
                };
                async move {
                    let ct = StdCancellationToken::new();
                    let resp = match driver {
                        "oci.pull" => pull::Driver::new().parse(req, &ct).await,
                        "oci.push" => push::Driver::new().parse(req, &ct).await,
                        "oci.load" => load::Driver::new().parse(req, &ct).await,
                        "oci.exists" => exists::Driver::new().parse(req, &ct).await,
                        "oci.tag" => tag::Driver::new().parse(req, &ct).await,
                        "oci.layer" => layer::Driver::new().parse(req, &ct).await,
                        "oci.index" => index::Driver::new().parse(req, &ct).await,
                        _ => image::Driver::new().parse(req, &ct).await,
                    };
                    resp.unwrap_or_else(|e| panic!("{driver}: {e:#}"))
                        .target_def
                }
            };
            let plain: TargetDef = parse(None).await;
            assert_eq!(
                plain.resources.declared("cpu"),
                Some(Resources::IO_CPU),
                "{driver}"
            );
            let heavy = parse(Some(Value::Map([("cpu".to_owned(), Value::Int(2))].into()))).await;
            assert_eq!(heavy.resources.declared("cpu"), Some("2"), "{driver}");
            assert_eq!(heavy.hash, plain.hash, "{driver}: resources are unhashed");
        }
    }

    /// The two readers of a dep's `.list` over one request: an origin with no
    /// input, an empty list, one line and two lines. "No dep input" stays an
    /// empty set for `dep_files` and an error of its own for
    /// `dep_single_file`.
    #[test]
    fn dep_list_readers_on_missing_empty_one_and_two_lines() {
        use super::testfake::{Sandbox, run_request};
        let sbx = Sandbox::new("app");
        let (a, b) = (sbx.ws.join("a.tar"), sbx.ws.join("b.tar"));
        let def = hplugin::driver::targetdef::TargetDef::default();
        let rid = "req".to_string();
        let req = run_request(
            &rid,
            "hashin",
            &def,
            &sbx,
            &[
                ("empty", vec![]),
                ("one", vec![a.clone()]),
                ("two", vec![a.clone(), b.clone()]),
            ],
        );

        assert!(dep_files(&req, "missing").expect("missing").is_empty());
        let err = format!(
            "{:#}",
            dep_single_file(&req, "missing").expect_err("missing")
        );
        assert!(err.contains("no such dep input"), "got: {err}");

        assert!(dep_files(&req, "empty").expect("empty").is_empty());
        let err = format!("{:#}", dep_single_file(&req, "empty").expect_err("empty"));
        assert!(err.contains("produced no files"), "got: {err}");

        assert_eq!(dep_files(&req, "one").expect("one"), vec![a.clone()]);
        assert_eq!(dep_single_file(&req, "one").expect("one"), a);

        assert_eq!(dep_files(&req, "two").expect("two"), vec![a, b]);
        let err = format!("{:#}", dep_single_file(&req, "two").expect_err("two"));
        assert!(err.contains("more than one file"), "got: {err}");

        // The origin id is internal, so an error never names it. It names the
        // dep's producer when there is one.
        for origin in ["o1-origin", "empty", "two"] {
            let err = format!("{:#}", dep_single_file(&req, origin).expect_err(origin));
            assert!(!err.contains(&format!("{origin:?}")), "got: {err}");
            assert!(!err.contains("o1-origin"), "got: {err}");
            if origin != "o1-origin" {
                assert!(err.contains("//test:dep"), "got: {err}");
            }
        }
    }
}
