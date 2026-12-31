//! The `oci_load` driver: loads an image archive (produced by a `docker_build`
//! target) into the local docker daemon.
//!
//! It is an *action*, not an artifact: it changes the host daemon's image store,
//! so it is **not cached** and runs every time. A run first asks the daemon what
//! the ref names. When that is already this image (by content, not by name), it
//! loads nothing and only writes the ref file.
//!
//! It talks to the daemon's API directly (`bollard`, `/images/load`), so it
//! needs neither skopeo nor the `docker` CLI. It converts the image first:
//! `docker load` accepts an OCI archive only on a daemon with the containerd
//! image store, which is not the default everywhere. So the image is rewritten
//! into a docker-format archive, its layers still compressed (see
//! [`super::archive::write_docker_archive`]).
//!
//! # Tagging
//!
//! With no `tag`, the image is tagged by **content**: the image target's address
//! as the repository, this load's input hash as the tag.
//!
//! The ref is the target's **output**, so a consumer reads it. A derived tag
//! holds an input hash, which nobody can work out by hand:
//!
//! ```console
//! $ heph run --cat-out //app:load
//! app_img:9f2c4e1b7a0d3856
//! $ docker run --rm "$(heph run --cat-out //app:load)"
//! ```
//!
//! The output is not a digest-pinned `repo@sha256:…`, because `docker load` fills
//! in `RepoDigests` only under the containerd image store. On the classic store,
//! a digest ref sends `docker run` to a registry for an image the daemon already
//! holds. The tag ref resolves on both stores, and with no explicit `tag` it is
//! content-addressed too.
//!
//! The derived tag says *which image this is*. A tag written in a BUILD file
//! says only which image was loaded last: two branches, or a rebuild after a
//! change, share it, and `docker run app:dev` can silently run the wrong image.
//! The derived tag changes when the image changes, two people on the same commit
//! get the same one, and it follows from the graph.
//!
//! `tag` overrides the repository, or the repository and the tag:
//!
//! ```python
//! oci_load(image = ":img")                        # app_img:9f2c4e1b7a0d3856
//! oci_load(image = ":img", tag = "ghcr.io/me/app")# ghcr.io/me/app:9f2c4e1b7a0d3856
//! oci_load(image = ":img", tag = "app:dev")       # app:dev
//! ```
//!
//! A ref with no tag on it names the repository and keeps the derived tag. Most
//! BUILD files want this: a person reads the repository, and a name derived from
//! an address is rarely what a team calls its service. Name both when a person
//! has to type the whole ref.
//!
//! A daemon tag holds one image, so loading a **multi-platform** archive means
//! choosing an instance: `platform` (default Linux on the host's architecture).
//! This driver chooses it while it assembles the archive. A default that follows
//! the host's OS would be `darwin` on a Mac, which no Linux manifest list
//! contains.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, TargetAddr,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

use super::{
    archive::{Blob, Layout},
    basename, dep_single_file, ws_path,
};

const IMAGE_ORIGIN: &str = "image";

/// Config for an `oci_load` target.
#[derive(Spec)]
struct OciLoadSpec {
    /// Target address of the image to load, e.g. a `docker_build` target. Only its
    /// archive output (group `""`) is consumed.
    #[spec(required)]
    image: String,
    /// Local ref to give the loaded image, e.g. `app:dev`.
    ///
    /// Optional, and it takes either half of a ref:
    ///
    /// | `tag` | loads as |
    /// |---|---|
    /// | unset | `app_img:9f2c4e1b7a0d3856` |
    /// | `"app"` | `app:9f2c4e1b7a0d3856` |
    /// | `"ghcr.io/me/app"` | `ghcr.io/me/app:9f2c4e1b7a0d3856` |
    /// | `"app:dev"` | `app:dev` |
    ///
    /// A value with no tag on it names the **repository** and leaves the tag
    /// derived. The derived tag names exactly what was built: it changes when
    /// the image changes, and two people running the same commit get the same
    /// one. The repository is the part a person reads, and a name derived from
    /// an address is rarely what a team calls its service.
    ///
    /// A tag you name says only which image was loaded *last*, so name one only
    /// when a person has to type it. Either way the full ref is the target's
    /// output, so a script can read it.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    tag: Option<String>,
    /// Which instance to load out of a **multi-platform** archive, as `os/arch`
    /// (e.g. `linux/amd64`). Defaults to Linux on the host's architecture.
    ///
    /// A daemon holds one image per tag, so a multi-arch archive built by
    /// `docker_build(platforms = [...])` must be narrowed to one instance. The
    /// default does not follow the host's OS: that is `darwin` on macOS, which no
    /// Linux manifest list holds, so the load would fail there.
    ///
    /// An archive holding a single image loads that image whichever `os/arch`
    /// `platform` names; the choice only applies when there is more than one.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    platform: Option<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. IO-bound: an undeclared `cpu` costs 0.1. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct OciLoadDef {
    /// The tag half of the ref. `None` derives one from the input hash at run
    /// time, which is the only part of the ref `parse` cannot settle.
    tag: Option<String>,
    /// The repository half of the ref: what `tag` named. When it named nothing,
    /// a name derived from the **image** target's address, where
    /// `//cmd/server:img` becomes `cmd_server_img`.
    ///
    /// The image target's address, not this load target's, because the
    /// repository names what you are about to run. It is resolved at parse, so a
    /// name that cannot become a legal repository is a BUILD-file error, not an
    /// error from the daemon.
    repo: String,
    /// The `os/arch` instance taken out of the archive. Always concrete, and
    /// never the host's own OS: a multi-arch archive has no `darwin` instance
    /// to match on macOS.
    platform: String,
    /// Workspace-relative path of the output file holding the ref the image was
    /// tagged with. Derived from the target name; not settable.
    ref_out: String,
}

/// Bump it when the hashed fields change meaning, or when the output changes.
/// A load is not cached, but a derived tag is the target's input hash, so a bump
/// also changes every derived tag.
const OCI_LOAD_FORMAT_VERSION: u32 = 6;

impl Hash for OciLoadDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        OCI_LOAD_FORMAT_VERSION.hash(state);
        self.tag.hash(state);
        self.repo.hash(state);
        self.platform.hash(state);
        self.ref_out.hash(state);
    }
}

/// Split a ref written in a BUILD file into its repository and, if it carries
/// one, its tag. `("app", None)` means "tag this repository, derive the tag".
///
/// The `:` that separates a tag is not simply the last one: `localhost:5000/app`
/// is a repository on a port, with no tag at all, and splitting it at that colon
/// would tag a repository called `localhost` with `5000/app`. A tag can only
/// live in the ref's final path component, so a `:` before the last `/` is a
/// port and belongs to the repository.
///
/// Everything left of the tag is kept **as written**. [`docker_repo`] avoids
/// names that docker reads as a registry host, but someone who writes
/// `ghcr.io/me/app` asks for exactly that.
fn split_ref(r: &str) -> anyhow::Result<(String, Option<String>)> {
    anyhow::ensure!(!r.is_empty(), "`tag` is empty; drop it to derive the ref");
    // A digest names an image that already exists by content. No tag can move
    // onto it, and `docker tag` rejects it.
    anyhow::ensure!(
        !r.contains('@'),
        "`tag` {r:?} is pinned to a digest; a load tags an image, so give it a `repository` or a \
         `repository:tag`"
    );

    let (repo, tag) = match r.rsplit_once(':') {
        // Anything after the last `:` that still holds a `/` means that colon
        // was a registry port and the ref carries no tag at all.
        Some((repo, tag)) if !tag.contains('/') => (repo, Some(tag)),
        _ => (r, None),
    };

    anyhow::ensure!(
        !repo.is_empty(),
        "`tag` {r:?} has no repository before the `:`"
    );
    anyhow::ensure!(
        tag != Some(""),
        "`tag` {r:?} ends in a `:` with no tag after it; drop the `:` to derive the tag"
    );
    Ok((repo.to_string(), tag.map(str::to_string)))
}

/// A docker repository name derived from a target address.
///
/// `//cmd/server:img` becomes `cmd_server_img`; `//app:img@v=linux_amd64`
/// becomes `app_img-v-linux-amd64`, so two variants of one target do not land
/// on one name.
///
/// The name is **one component, joined by `_`**, not a `/`-separated path. In a
/// path, docker reads a first component that holds a `.` or a `:` as a *registry
/// host*. `docker run` of `example.com/svc/img` would then pull from a registry
/// that does not exist. A single component is not read that way, and
/// `docker images` shows one flat row per target.
///
/// The reference grammar is narrow: a component is
/// `[a-z0-9]+([._]|__|[-]+[a-z0-9]+)*`. A heph address allows more, so every
/// character outside `[a-z0-9]` becomes `-`, and each address segment loses its
/// leading and trailing dashes before the join. `_` is therefore only this
/// function's separator, one at a time, between non-empty segments. The grammar
/// rejects a run of three (`___`).
fn docker_repo(addr: &hmodel::htaddr::Addr) -> anyhow::Result<String> {
    fn component(raw: &str) -> String {
        let mapped: String = raw
            .chars()
            .map(|c| {
                let c = c.to_ascii_lowercase();
                if c.is_ascii_alphanumeric() { c } else { '-' }
            })
            .collect();
        mapped.trim_matches('-').to_string()
    }

    let mut parts: Vec<String> = addr
        .package
        .as_str()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(component)
        .filter(|s| !s.is_empty())
        .collect();

    // Variants are different images and must not share a repository: the tag
    // distinguishes them by hash, but `docker images` would show two rows under
    // one name with nothing to tell them apart.
    let mut name = component(&addr.name);
    for (k, v) in &addr.args {
        name.push('-');
        name.push_str(&component(k));
        name.push('-');
        name.push_str(&component(v));
    }
    anyhow::ensure!(
        !name.is_empty(),
        "the image target's name {:?} has no character a docker repository name can hold \
         (it takes `a-z0-9`); name the repository yourself with `tag = \"my-app\"`",
        addr.name
    );
    parts.push(name);

    let repo = parts.join("_");
    // Docker reads `localhost` as a registry host even without a `.` or a `:`,
    // so `docker run` would go to the network and not to the loaded image. Only
    // a root-package target called `localhost` gives this name.
    if repo == "localhost" {
        return Ok("heph_localhost".to_string());
    }
    Ok(repo)
}

/// Connect to the daemon the docker CLI would use.
///
/// `bollard` honours `$DOCKER_HOST` and otherwise assumes
/// `/var/run/docker.sock`. That is wrong on a machine that uses a docker
/// *context* (OrbStack, Colima, Rancher, a rootless Podman). There, the default
/// socket is often a stale Docker Desktop one that accepts the connection and
/// never answers, so the load hangs for two minutes. This function reads the
/// current context's endpoint, as the CLI does.
fn connect_daemon() -> anyhow::Result<bollard::Docker> {
    if std::env::var_os("DOCKER_HOST").is_some() {
        // An explicit host wins, exactly as it does for the CLI.
        return bollard::Docker::connect_with_defaults()
            .context("connect to the docker daemon named by $DOCKER_HOST");
    }
    if let Some(host) = current_context_host() {
        return bollard::Docker::connect_with_socket(&host, 120, bollard::API_DEFAULT_VERSION)
            .with_context(|| format!("connect to the docker daemon at {host}"));
    }
    bollard::Docker::connect_with_local_defaults()
        .context("connect to the docker daemon (is it running?)")
}

/// The unix socket of the docker CLI's current context, if it names one.
///
/// Read from `~/.docker`, the files the CLI itself reads. Running
/// `docker context inspect` would spawn a process on every load.
fn current_context_host() -> Option<String> {
    let home = match std::env::var_os("DOCKER_CONFIG") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".docker"),
    };
    let name = std::fs::read_to_string(home.join("config.json"))
        .ok()
        .and_then(|raw| {
            serde_json::from_str::<serde_json::Value>(&raw)
                .ok()?
                .get("currentContext")?
                .as_str()
                .map(str::to_string)
        })?;
    if name == "default" {
        return None;
    }
    // The CLI stores each context under the sha256 of its name.
    let digest = super::archive::sha256_digest(name.as_bytes());
    let hex = digest.strip_prefix("sha256:")?;
    let meta = home.join("contexts/meta").join(hex).join("meta.json");
    let raw = std::fs::read_to_string(meta).ok()?;
    let host = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()?
        .get("Endpoints")?
        .get("docker")?
        .get("Host")?
        .as_str()?
        .to_string();
    host.strip_prefix("unix://").map(str::to_string)
}

/// Whether the daemon's answer to inspecting `image` says that ref already
/// names this exact image.
///
/// Which digest is the image's id depends on the daemon's image store: the
/// config digest on the classic one, the manifest's on the containerd one.
/// Either is a content address covering every layer (the config lists their
/// uncompressed digests), so a ref resolving to either is already this image.
/// That the ref exists is not enough: anyone can move an explicit `tag`, and a
/// stale one must be loaded over.
///
/// The check misses one state that a load would repair: on the containerd store,
/// an image record whose layer blobs were removed out of band (e.g. pulled back
/// from a registry after a `docker rmi`). It still runs, since its snapshots
/// are there, but a `docker save` or `push` of it fails. This limitation is
/// accepted: the check exists to make the common rerun cheap.
///
/// The check is only a shortcut, so an answer it cannot read is "not held" and
/// the load goes ahead. A missing ref (404) is the ordinary "not loaded yet".
/// Any other response, such as a socket proxy that refuses the inspect or a
/// broken record that a load would overwrite, must not fail a run that could
/// load the image. Only a daemon that cannot be reached is an error, since the
/// upload would fail the same way after converting the whole image.
fn holds_image(
    inspected: Result<bollard::models::ImageInspect, bollard::errors::Error>,
    image: &str,
    config_digest: &str,
    manifest_digest: &str,
) -> anyhow::Result<bool> {
    match inspected {
        Ok(found) => Ok(found
            .id
            .is_some_and(|id| id == config_digest || id == manifest_digest)),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code,
            message,
        }) => {
            if status_code != 404 {
                tracing::debug!(%image, status_code, %message, "the daemon would not say what the ref names; loading it");
            }
            Ok(false)
        }
        Err(e) => Err(e).with_context(|| format!("look up {image} in the docker daemon")),
    }
}

/// Load one image instance into the daemon and tag it `repo:tag`, converting
/// it to a docker-format archive at `docker_tar` on the way.
async fn load_and_tag(
    docker: &bollard::Docker,
    docker_tar: &std::path::Path,
    layout: &Layout,
    manifest: &oci_client::manifest::OciImageManifest,
    manifest_digest: &str,
    repo: &str,
    tag: &str,
) -> anyhow::Result<()> {
    let image = format!("{repo}:{tag}");
    super::archive::write_docker_archive(docker_tar, layout, manifest, manifest_digest, &image)
        .context("convert the image to a docker-format archive")?;

    // Mapped, not read: the archive is the whole image, and reading it would
    // make the image's size the driver's peak heap.
    let bytes = super::registry::blob_body(&Blob::File(docker_tar.to_path_buf()))
        .with_context(|| format!("read {docker_tar:?}"))?;

    use futures::StreamExt as _;
    let mut stream = docker.import_image(
        bollard::query_parameters::ImportImageOptions::default(),
        bollard::body_full(bytes),
        None,
    );
    // The daemon reports the load and names what it loaded. Only that name
    // reliably identifies the new image: under the containerd image store its
    // id is not the config digest, so a guess gets a 404.
    let mut narration = String::new();
    while let Some(item) = stream.next().await {
        let info = item.context("load image into the docker daemon")?;
        // The daemon reports a rejected image as a frame on an otherwise
        // successful stream, not as a transport error.
        if let Some(err) = info.error_detail {
            anyhow::bail!(
                "docker rejected the image: {}",
                err.message.unwrap_or_default()
            );
        }
        if let Some(line) = info.stream {
            narration.push_str(&line);
        }
    }
    let loaded = super::parse_docker_load_ref(&narration)
        .context("the daemon accepted the archive but did not say what it loaded")?;

    // Tag explicitly, and do not rely on `RepoTags` in `manifest.json`: with
    // both an `index.json` and a `manifest.json` in the archive, a
    // containerd-backed daemon takes the OCI path and ignores RepoTags,
    // leaving a `<none>:<none>` image the user cannot run.
    //
    // The two halves are passed as `parse` separated them, never split again
    // out of `image`: the last `:` of `localhost:5000/app` is a registry port,
    // and splitting there would tag a repository called `localhost` with
    // `5000/app`.
    docker
        .tag_image(
            &loaded,
            Some(bollard::query_parameters::TagImageOptions {
                repo: Some(repo.to_string()),
                tag: Some(tag.to_string()),
            }),
        )
        .await
        .with_context(|| format!("tag the loaded image as {image}"))?;
    Ok(())
}

/// Stateless: the daemon connection is made per load from the ambient docker
/// environment, and the driver runs no host binary.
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
            name: "load".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        OciLoadSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec = OciLoadSpec::from(&req.target_spec.config).context("parse oci_load config")?;
        let platform =
            super::normalize_platform(&spec.platform.unwrap_or_else(super::default_platform))
                .context("`platform`")?;

        let mut image_ref = TargetAddr::parse(&spec.image, &addr.package)
            .with_context(|| format!("parse image ref {:?}", spec.image))?;
        super::pin_archive_group(&mut image_ref, &spec.image)?;

        // Only the half the BUILD file left out is derived. `docker_repo` runs
        // only when the BUILD file names no repository. Its error advises to name
        // one, and that works because a named repository never reaches it.
        let (repo, tag) = match &spec.tag {
            Some(r) => split_ref(r)?,
            None => (docker_repo(&image_ref.r#ref)?, None),
        };

        let ref_out = ws_path(addr.package.as_str(), &format!("{}.ref", addr.name));
        let def = OciLoadDef {
            tag,
            repo,
            platform,
            ref_out: ref_out.clone(),
        };
        let hash = {
            let mut h =
                DebugHasher::new(Xxh3Default::new(), || format!("oci_load_{}", addr.format()));
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: vec![Input {
                    dep_name: String::new(),
                    r#ref: image_ref,
                    mode: InputMode::Standard,
                    origin: InputOrigin::Unspecified,
                    origin_id: IMAGE_ORIGIN.to_string(),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                }],
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutPath {
                        content: Content::FilePath(ref_out),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                hash,
                resources: spec
                    .resources
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::IO_CPU,
                    )
                    .context("oci.load resources")?,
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
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<OciLoadDef>().clone();
        // `parse` settled the repository and, if the BUILD file gave one, the
        // tag. A derived tag can only be filled in here: the engine computes
        // `hashin` after `parse` has run.
        let Some(tag) = def.tag.as_deref().or(req.request.hashin) else {
            anyhow::bail!(
                "{} has no tag to load the image as: a tag is derived from the run's cache key, \
                 and this run has none. Set one: `tag = \"{}:<tag>\"`",
                req.request.target.addr.format(),
                def.repo
            );
        };
        let path = dep_single_file(&req, IMAGE_ORIGIN)?;
        let layout =
            Layout::read(&path).with_context(|| format!("read the image to load from {path:?}"))?;

        // A daemon tag holds one image, so pick the instance here. Not every
        // daemon understands a manifest list.
        let (manifest, manifest_digest) = super::select_platform(&layout, &def.platform)?;

        let image = format!("{}:{}", def.repo, tag);

        let docker = connect_daemon()?;
        // The run is uncached, so on a rerun the daemon usually holds the image
        // under this ref already. Converting and uploading it again would copy
        // the whole image twice (the archive on disk, then the socket), and the
        // daemon would read every layer again. For a large image that takes tens
        // of seconds and changes nothing.
        let held = holds_image(
            docker.inspect_image(&image).await,
            &image,
            &manifest.config.digest,
            &manifest_digest,
        )?;
        if held {
            tracing::debug!(
                target_addr = %req.request.target.addr.format(),
                %image,
                "the daemon already holds this image under the ref; not loading it again"
            );
        } else {
            load_and_tag(
                &docker,
                &req.sandbox_dir.join("oci-load-docker.tar"),
                &layout,
                &manifest,
                &manifest_digest,
                &def.repo,
                tag,
            )
            .await?;
        }

        // Written only once the tag is in the daemon, because the output promises
        // that this ref resolves.
        //
        // The output is the ref, not the digest. `repo:tag` resolves on any
        // daemon, whichever image store it runs. A digest-pinned
        // `repo@sha256:…` resolves only under the containerd image store: on the
        // classic one a `docker load` leaves `RepoDigests` empty, so `docker run`
        // would go to a registry for an image that is already local. With no
        // explicit `tag`, the ref is content-addressed too.
        let ref_path = req.sandbox_pkg_dir.join(basename(&def.ref_out)?);
        tokio::fs::write(&ref_path, &image)
            .await
            .with_context(|| format!("write the loaded image ref to {ref_path:?}"))?;

        Ok(ManagedRunResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testfake::{Sandbox, run_request};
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
                driver: "oci.load".to_string(),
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

    const CONFIG: &str = "sha256:c0f1";
    const MANIFEST: &str = "sha256:3a71";

    fn inspected(
        id: Option<&str>,
    ) -> Result<bollard::models::ImageInspect, bollard::errors::Error> {
        Ok(bollard::models::ImageInspect {
            id: id.map(str::to_string),
            ..Default::default()
        })
    }

    fn daemon_error(
        status_code: u16,
    ) -> Result<bollard::models::ImageInspect, bollard::errors::Error> {
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: "boom".to_string(),
        })
    }

    fn held(
        inspected: Result<bollard::models::ImageInspect, bollard::errors::Error>,
    ) -> anyhow::Result<bool> {
        holds_image(inspected, "app:dev", CONFIG, MANIFEST)
    }

    /// Either store's id for this image means the load would change nothing:
    /// the classic store reports the config digest, containerd the manifest's.
    #[test]
    fn a_ref_naming_this_image_on_either_store_is_held() {
        for id in [CONFIG, MANIFEST] {
            assert!(held(inspected(Some(id))).expect("answer"), "{id}");
        }
    }

    /// Anyone can move a tag, so one that points at another image is loaded
    /// over. A matching name is not enough.
    #[test]
    fn a_ref_naming_another_image_is_not_held() {
        assert!(!held(inspected(Some("sha256:0the"))).expect("answer"));
        assert!(!held(inspected(None)).expect("answer"));
    }

    /// The check is a shortcut. A missing ref, or any answer that is not the
    /// image (a proxy refusing the inspect, a broken record), means load. It
    /// must not fail a run that could load the image.
    #[test]
    fn an_unreadable_answer_is_not_held() {
        for status in [404, 403, 500] {
            assert!(!held(daemon_error(status)).expect("answer"), "{status}");
        }
    }

    /// A daemon that cannot be reached fails here, naming the ref. Otherwise
    /// the whole image would be converted for an upload that fails the same way.
    #[test]
    fn an_unreachable_daemon_is_an_error_naming_the_ref() {
        let err = held(Err(bollard::errors::Error::RequestTimeoutError))
            .expect_err("a timeout is not an answer");
        assert!(format!("{err:#}").contains("app:dev"), "{err:#}");
    }

    /// Without `platform`, the def records Linux on the host's architecture. A
    /// default that followed the host's OS would match nothing on macOS.
    #[tokio::test]
    async fn parse_defaults_platform_to_linux_host_arch() {
        let resp = parse(
            "//app:load",
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("tag", Value::String("app:dev".to_string())),
            ]),
        )
        .await;
        let platform = resp.target_def.def::<OciLoadDef>().platform.clone();
        assert!(platform.starts_with("linux/"), "got: {platform}");
    }

    /// Loading the amd64 instance and loading the arm64 one are different
    /// actions; they must not collapse to one def.
    #[tokio::test]
    async fn parse_hash_differs_per_platform() {
        let base = |p: &str| {
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("tag", Value::String("app:dev".to_string())),
                ("platform", Value::String(p.to_string())),
            ])
        };
        let a = parse("//app:load", base("linux/amd64")).await;
        let b = parse("//app:load", base("linux/arm64")).await;
        assert_ne!(a.target_def.hash, b.target_def.hash);
    }

    /// A repository name is built out of the *image* target's address, and the
    /// grammar it has to fit is much narrower than an address: lowercase
    /// alphanumerics and a few separators, per path component.
    #[test]
    fn repositories_are_derived_from_the_image_address() {
        let repo = |a: &str| docker_repo(&parse_addr(a).expect("addr")).expect("repo");

        assert_eq!(repo("//cmd/server:img"), "cmd_server_img");
        assert_eq!(repo("//:img"), "img");
        // Uppercase and underscores are not in the grammar.
        assert_eq!(repo("//Cmd/My_Server:Img"), "cmd_my-server_img");

        // The segments are joined with `_`, because docker does not read a
        // single component as a registry host. A `.` in the first component of
        // a *path* makes docker treat it as a hostname, and `docker run` goes
        // to the network.
        assert_eq!(repo("//example.com/svc:img"), "example-com_svc_img");
        // `localhost` is a host by name alone, but only when it is the whole
        // first component. After the join it is not.
        assert_eq!(repo("//localhost:img"), "localhost_img");
        assert_eq!(repo("//:localhost"), "heph_localhost");

        // `_` is this function's separator and appears one at a time: the
        // grammar allows `_` and `__` between alphanumerics but not `___`.
        assert!(
            !repo("//a/_/b:_c_").contains("___"),
            "a run of three underscores is not a legal repository name"
        );
    }

    /// Two variants of one target are two different images. They must not share
    /// a repository, or `docker images` shows two rows under one name with
    /// nothing to tell them apart.
    #[test]
    fn variants_get_their_own_repository() {
        let repo = |a: &str| docker_repo(&parse_addr(a).expect("addr")).expect("repo");
        assert_eq!(repo("//app:img@v=linux_amd64"), "app_img-v-linux-amd64");
        assert_ne!(
            repo("//app:img@v=linux_amd64"),
            repo("//app:img@v=linux_arm64")
        );
    }

    /// A name with nothing a repository can hold fails in `parse`, and the error
    /// says what to do. The daemon would only report a reference-format error.
    #[test]
    fn an_unrepresentable_name_is_a_build_file_error() {
        let addr = parse_addr("//app:___").expect("addr");
        let err = format!("{:#}", docker_repo(&addr).expect_err("unrepresentable"));
        assert!(err.contains("`tag = \"my-app\"`"), "got: {err}");
    }

    /// The error for an address that holds no legal repository name advises to
    /// name the repository, and that must work. A repository is derived only when
    /// the BUILD file gives none.
    #[tokio::test]
    async fn naming_the_repository_rescues_an_unrepresentable_image_name() {
        let resp = parse(
            "//app:load",
            cfg(&[
                ("image", Value::String(":___".to_string())),
                ("tag", Value::String("my-app".to_string())),
            ]),
        )
        .await;
        assert_eq!(resp.target_def.def::<OciLoadDef>().repo, "my-app");
    }

    /// `tag` is optional. Without it a ref is derived, so the load does not leave
    /// an untagged `<none>:<none>` image.
    #[tokio::test]
    async fn parse_needs_no_tag() {
        let resp = parse(
            "//app:load",
            cfg(&[("image", Value::String(":img".to_string()))]),
        )
        .await;
        let def = resp.target_def.def::<OciLoadDef>();
        assert_eq!(
            def.repo, "app_img",
            "the repo follows the image, not the load"
        );
        assert!(def.tag.is_none());
    }

    /// A run without a cache key has nothing to derive a tag from. It says so
    /// before it reads the image or looks for a daemon, and says what to set.
    #[tokio::test]
    async fn a_run_without_a_key_needs_a_tag() {
        let failed = async |tag: Option<&str>| {
            let mut config = cfg(&[("image", Value::String(":img".to_string()))]);
            config.extend(tag.map(|t| ("tag".to_string(), Value::String(t.to_string()))));
            let def = parse("//app:load", config).await.target_def;
            let sandbox = Sandbox::new("app");
            let id = "r".to_string();
            let mut req = run_request(&id, "hashin", &def, &sandbox, &[]);
            req.request.hashin = None;
            let ran = Driver::new().run(req, &StdCancellationToken::new()).await;
            format!("{:#}", ran.err().expect("it has no image"))
        };
        let says = "//app:load has no tag to load the image as: a tag is derived from the run's \
                    cache key, and this run has none. Set one: `tag = \"app_img:<tag>\"`";
        assert_eq!(failed(None).await, says);
        // Its own tag needs no key, so what stops it is the missing image.
        let err = failed(Some("app:v1")).await;
        assert!(!err.contains("cache key"), "{err}");
    }

    /// A `tag` with no tag in it names the *repository* and leaves the tag
    /// derived.
    #[tokio::test]
    async fn a_ref_without_a_tag_keeps_the_derived_tag() {
        for r in ["app", "ghcr.io/me/app", "localhost:5000/app"] {
            let resp = parse(
                "//app:load",
                cfg(&[
                    ("image", Value::String(":img".to_string())),
                    ("tag", Value::String(r.to_string())),
                ]),
            )
            .await;
            let def = resp.target_def.def::<OciLoadDef>();
            assert_eq!(def.repo, r, "the repository is carried through as written");
            assert!(def.tag.is_none(), "{r} names no tag, so it stays derived");
        }
    }

    /// The `:` that separates a tag lives in the ref's last component. The one in
    /// `localhost:5000/app` is a registry port, and splitting there would tag a
    /// repository called `localhost` with `5000/app`.
    #[test]
    fn a_registry_port_is_not_a_tag() {
        let split = |r: &str| split_ref(r).expect("ref");
        assert_eq!(split("app:dev"), ("app".into(), Some("dev".into())));
        assert_eq!(split("app"), ("app".into(), None));
        assert_eq!(
            split("localhost:5000/app"),
            ("localhost:5000/app".into(), None)
        );
        assert_eq!(
            split("localhost:5000/app:dev"),
            ("localhost:5000/app".into(), Some("dev".into()))
        );
    }

    /// A ref that cannot be tagged is a BUILD-file error at parse. Otherwise the
    /// daemon would reject it after the image is loaded.
    #[test]
    fn a_ref_that_cannot_be_tagged_is_rejected() {
        for r in ["", ":dev", "app:", "app@sha256:abc"] {
            let Err(err) = split_ref(r) else {
                panic!("{r:?} names no image the daemon can tag; it must be rejected");
            };
            assert!(format!("{err:#}").contains("`tag`"), "{r:?}: {err:#}");
        }
    }

    /// The tag is part of the def: a load under another name is another action
    /// on the daemon.
    #[tokio::test]
    async fn an_extra_tag_changes_the_def() {
        let bare = parse(
            "//app:load",
            cfg(&[("image", Value::String(":img".to_string()))]),
        )
        .await;
        let tagged = parse(
            "//app:load",
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("tag", Value::String("app:dev".to_string())),
            ]),
        )
        .await;
        assert_ne!(bare.target_def.hash, tagged.target_def.hash);
    }

    /// Two load targets pointing at *different* images must not tag one
    /// repository, because the name says which image it is.
    #[tokio::test]
    async fn the_repo_follows_which_image_is_loaded() {
        let a = parse(
            "//app:load",
            cfg(&[("image", Value::String("//svc/api:img".to_string()))]),
        )
        .await;
        let b = parse(
            "//app:load",
            cfg(&[("image", Value::String("//svc/web:img".to_string()))]),
        )
        .await;
        assert_eq!(a.target_def.def::<OciLoadDef>().repo, "svc_api_img");
        assert_eq!(b.target_def.def::<OciLoadDef>().repo, "svc_web_img");
    }

    /// The ref the image was tagged with is the target's output. Without it,
    /// nothing downstream can name the loaded image, because a derived tag is an
    /// input hash.
    #[tokio::test]
    async fn parse_declares_the_loaded_ref_as_its_output() {
        let resp = parse(
            "//app:load",
            cfg(&[("image", Value::String(":img".to_string()))]),
        )
        .await;

        let outputs = &resp.target_def.outputs;
        assert_eq!(outputs.len(), 1);
        // The default group: the ref is the whole of what this target produces.
        assert_eq!(outputs[0].group, "");
        // Exactly one path: `oci.runner` reads a target `image`'s single
        // output as the ref, and a second file would make that fail.
        assert_eq!(outputs[0].paths.len(), 1, "{:?}", outputs[0].paths);
        assert!(
            matches!(&outputs[0].paths[0].content, Content::FilePath(p) if p == "app/load.ref"),
            "got: {:?}",
            outputs[0].paths[0].content
        );
    }

    /// The output file is named after the *load* target, not the image.
    /// Otherwise two loads of one image in a package would write to one path and
    /// collect each other's ref.
    #[tokio::test]
    async fn each_load_target_writes_its_own_ref_file() {
        async fn path(addr: &str) -> String {
            let resp = parse(addr, cfg(&[("image", Value::String(":img".to_string()))])).await;
            match &resp.target_def.outputs[0].paths[0].content {
                Content::FilePath(p) => p.clone(),
                other => panic!("expected a file path, got: {other:?}"),
            }
        }
        assert_eq!(path("//app:load_amd64").await, "app/load_amd64.ref");
        assert_ne!(
            path("//app:load_amd64").await,
            path("//app:load_arm64").await
        );
    }

    /// The `digest` group holds a text file, and the driver needs the image
    /// archive.
    #[tokio::test]
    async fn parse_rejects_an_explicit_output_group() {
        let err = Driver::new()
            .parse(
                parse_req(
                    "//app:load",
                    cfg(&[
                        ("image", Value::String(":img|digest".to_string())),
                        ("tag", Value::String("t".to_string())),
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
