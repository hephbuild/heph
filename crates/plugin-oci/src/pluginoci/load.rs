//! The `oci_load` driver: loads an image archive (produced by a `docker_build`
//! target) into the local docker daemon.
//!
//! An *action*, not an artifact: it mutates the host daemon's image store and is
//! therefore **not cached** — it runs every time. A run first asks the daemon
//! what the ref names, and when that is already this image (by content, not by
//! name) it loads nothing: only the ref file is written.
//!
//! Talks to the daemon's API directly (`bollard`, `/images/load`), so there is
//! no skopeo and no `docker` CLI on the path. What skopeo used to do invisibly
//! and is done here instead is the *conversion*: `docker load` accepts an OCI
//! archive only on a daemon with the containerd image store, which is still not
//! the default everywhere, so the image is rewritten into a docker-format
//! archive first, its layers still compressed (see
//! [`super::archive::write_docker_archive`]).
//!
//! # Tagging
//!
//! With no `tag`, the image is tagged by **content**: the image target's address
//! as the repository, this load's input hash as the tag.
//!
//! The ref it settled on is the target's **output**, so nothing downstream has
//! to reconstruct it — a derived tag holds an input hash, which is knowable from
//! the graph but not by hand:
//!
//! ```console
//! $ heph run --cat-out //app:load
//! app_img:9f2c4e1b7a0d3856
//! $ docker run --rm "$(heph run --cat-out //app:load)"
//! ```
//!
//! The ref rather than a digest-pinned `repo@sha256:…`: a `docker load` fills in
//! `RepoDigests` only under the containerd image store, so on the classic one a
//! digest ref sends `docker run` to a registry for an image that is already
//! sitting in the daemon. The ref was just handed to that daemon and resolves on
//! either — and with no explicit `tag` it is content-addressed anyway.
//!
//! A default is possible here at all because the useful property is not a name,
//! it is *which image is this*. A tag written in a BUILD file is a moving
//! target — it says which image was loaded last, so two branches, two people, or
//! a rebuild after a change all collide on it and `docker run app:dev` silently
//! runs the wrong thing. The derived one cannot: it changes when and only when
//! the image changes, two people on the same commit get the same string, and it
//! can be predicted from the graph rather than read out of a log.
//!
//! `tag` overrides it — either half of it, independently:
//!
//! ```python
//! oci_load(image = ":img")                        # app_img:9f2c4e1b7a0d3856
//! oci_load(image = ":img", tag = "ghcr.io/me/app")# ghcr.io/me/app:9f2c4e1b7a0d3856
//! oci_load(image = ":img", tag = "app:dev")       # app:dev
//! ```
//!
//! A ref with no tag on it names the repository and keeps the derived tag, which
//! is the combination most BUILD files want: the repository is what a human
//! reads, and no address heph can derive one from will ever be the name that
//! team calls the service — while the tag is what nobody should be writing by
//! hand. Naming both is for when a human has to type the whole thing.
//!
//! A daemon tag holds one image, so loading a **multi-platform** archive means
//! choosing an instance: `platform` (default Linux on the host's architecture).
//! The selection happens here, while assembling the archive, rather than being
//! delegated to a tool whose own default is the host's GOOS — `darwin` on a Mac,
//! which no Linux manifest list contains.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, TargetAddr,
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
    /// Target address of the image to load — a `docker_build` target. Only its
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
    /// derived — the middle ground between the two ends. The derived tag is what
    /// anything automated wants: it names exactly what was built, it changes when
    /// and only when the image changes, and two people running the same commit
    /// get the same string. The repository is the opposite — it is the part a
    /// human reads, and no address heph can derive one from will ever be the
    /// name that team calls the service. Splitting them lets a BUILD file fix the
    /// name without giving up the property.
    ///
    /// Naming the tag too says which image was loaded *last*, not which one is
    /// which, so do that only when a human has to type it. Either way the full
    /// ref is the target's output, so a script reads it rather than guessing.
    ///
    /// Deferrable: `${read://pkg:name}` is the contents of that target's single
    /// output (`"app:${read://app:version}"`). A literal is split and checked
    /// at parse; one with a reference, once it is resolved, at run. Not
    /// `${runtime_read://…}`: the ref selects what the daemon's tag points at.
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    tag: Option<Deferred<String>>,
    /// Which instance to load out of a **multi-platform** archive, as `os/arch`
    /// (e.g. `linux/amd64`). Defaults to Linux on the host's architecture.
    ///
    /// A daemon holds one image per tag, so a multi-arch archive built by
    /// `docker_build(platforms = [...])` must be narrowed to one instance on the way
    /// in. Left to skopeo's own default the choice would follow the host's
    /// GOOS/GOARCH — `darwin` on macOS, which no Linux manifest list matches, so
    /// the load would fail outright there.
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
#[serde(into = "OciLoadDefWire", try_from = "OciLoadDefWire")]
struct OciLoadDef {
    /// The ref the image is tagged with, as far as `parse` could settle it.
    r#ref: LoadRef,
    /// The `os/arch` instance taken out of the archive — always concrete, never
    /// "whatever the host is": a multi-arch archive has no `darwin` instance to
    /// match on macOS.
    platform: String,
    /// Workspace-relative path of the output file holding the ref the image was
    /// tagged with. Derived from the target name; not settable.
    ref_out: String,
}

/// The ref an `oci_load` tags its image with: split at parse, or — for a
/// computed `tag` — only at run, once it has a value. One or the other, never
/// a half-split ref beside an unresolved one.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LoadRef {
    /// A literal `tag`, or none: split by `parse`.
    Literal {
        /// The repository half of the ref: what `tag` named, or — when it
        /// named nothing — a name derived from the **image** target's address,
        /// where `//cmd/server:img` becomes `cmd_server_img`.
        ///
        /// The image target's, not this load target's: the repository names
        /// what you are about to run, and nobody names their load target after
        /// the image it loads. Resolved at parse so a name that cannot be made
        /// into a legal repository is a BUILD-file error, not a surprise from
        /// the daemon.
        repo: String,
        /// The tag half of the ref. `None` derives one from the input hash at
        /// run time, which is the only part of the ref `parse` cannot settle.
        tag: Option<String>,
    },
    /// A `tag` holding a `${read://…}`, unresolved: split into repository and
    /// tag at run, the way `parse` splits a literal.
    Read(Deferred<String>),
}

/// The serialized shape of [`OciLoadDef`]: the flat fields the def had before
/// `tag` was deferrable, so a literal's JSON is byte-identical to what it was,
/// plus `tag_read` for a computed `tag`, beside an empty `repo` and no `tag`.
#[derive(serde::Serialize, serde::Deserialize)]
struct OciLoadDefWire {
    tag: Option<String>,
    repo: String,
    platform: String,
    ref_out: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag_read: Option<Deferred<String>>,
}

impl From<OciLoadDef> for OciLoadDefWire {
    fn from(def: OciLoadDef) -> Self {
        let (repo, tag, tag_read) = match def.r#ref {
            LoadRef::Literal { repo, tag } => (repo, tag, None),
            LoadRef::Read(raw) => (String::new(), None, Some(raw)),
        };
        Self {
            tag,
            repo,
            platform: def.platform,
            ref_out: def.ref_out,
            tag_read,
        }
    }
}

impl TryFrom<OciLoadDefWire> for OciLoadDef {
    type Error = anyhow::Error;

    fn try_from(wire: OciLoadDefWire) -> anyhow::Result<Self> {
        let r#ref = match wire.tag_read {
            None => LoadRef::Literal {
                repo: wire.repo,
                tag: wire.tag,
            },
            Some(raw) => {
                // `parse` writes one or the other; a def holding both was not
                // made by it, and which half to believe is anybody's guess.
                anyhow::ensure!(
                    wire.repo.is_empty() && wire.tag.is_none(),
                    "oci_load def holds both a computed `tag` {:?} and a literal ref \
                     (repo {:?}, tag {:?})",
                    raw.raw(),
                    wire.repo,
                    wire.tag
                );
                LoadRef::Read(raw)
            }
        };
        Ok(Self {
            r#ref,
            platform: wire.platform,
            ref_out: wire.ref_out,
        })
    }
}

impl OciLoadDef {
    /// The repository and, if one was named, the tag: as `parse` split them,
    /// or for a computed `tag`, its resolved value split the same way.
    fn ref_halves(
        &self,
        req: &hplugin::driver::RunRequest<'_, '_>,
    ) -> anyhow::Result<(String, Option<String>)> {
        match &self.r#ref {
            LoadRef::Literal { repo, tag } => Ok((repo.clone(), tag.clone())),
            LoadRef::Read(raw) => {
                let value = req.resolve(raw).context("resolve `tag`")?;
                let resolved = || format!("`tag` {:?} resolved to {value:?}", raw.raw());
                // `split_ref`'s own refusal tells a literal to drop the field;
                // a computed one has nothing to drop.
                anyhow::ensure!(
                    !value.is_empty(),
                    "{}, which names no repository",
                    resolved()
                );
                split_ref(&value).with_context(resolved)
            }
        }
    }
}

/// v2: the skopeo path pins the loaded instance instead of following the host's
/// GOOS/GOARCH.
/// v3: loaded through the daemon API, converting to a docker-format archive on
/// the way in; `tool` and `format` are gone, so neither is in the key.
/// v4: `tag` is optional and defaults to a content-addressed name, so the
/// derived repository is part of the def.
/// v5: the ref the image was tagged with is written out as the target's output.
/// v6: `tag` is split into repository and tag at parse, so `repo` is whichever
/// of the two the ref named and `tag` is only ever the tag.
const OCI_LOAD_FORMAT_VERSION: u32 = 6;

impl Hash for OciLoadDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // The flat order the def had before `tag` was deferrable, so a literal
        // hashes as it did; a computed `tag` hashes as an empty literal, then
        // its text.
        let (repo, tag, read) = match &self.r#ref {
            LoadRef::Literal { repo, tag } => (repo.as_str(), tag.as_deref(), None),
            LoadRef::Read(raw) => ("", None, Some(raw)),
        };
        OCI_LOAD_FORMAT_VERSION.hash(state);
        tag.hash(state);
        repo.hash(state);
        self.platform.hash(state);
        self.ref_out.hash(state);
        if let Some(raw) = read {
            "tag_read".hash(state);
            raw.hash(state);
        }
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
/// Everything left of the tag is carried through **as written**. The
/// registry-host reading that [`docker_repo`] goes out of its way to avoid is
/// exactly what someone typing `ghcr.io/me/app` is asking for; the caution
/// belongs to names heph invents, not to names it was handed.
fn split_ref(r: &str) -> anyhow::Result<(String, Option<String>)> {
    anyhow::ensure!(!r.is_empty(), "`tag` is empty; drop it to derive the ref");
    // A digest names an image that already exists by content — there is nothing
    // to move a tag onto, and `docker tag` rejects it.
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
/// **One component, joined by `_`** rather than a `/`-separated path. A
/// multi-component name invites docker to read the first one as a *registry
/// host* — it does exactly that whenever that component holds a `.` or a `:` —
/// so `example.com/svc/img` turns `docker run` into a network pull from a
/// registry that does not exist. A single component can never be read that way,
/// and it keeps `docker images` one flat row per target.
///
/// The reference grammar is narrow — a component is
/// `[a-z0-9]+([._]|__|[-]+[a-z0-9]+)*` — and a heph address is not, so every
/// character outside `[a-z0-9]` becomes `-` and each address segment is trimmed
/// of leading and trailing dashes before being joined. `_` therefore only ever
/// appears as this function's own separator, one at a time, between non-empty
/// segments: never the `___` run the grammar rejects.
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
    // The one name docker reads as a registry host without needing a `.` or a
    // `:`. Only reachable from a root-package target literally called
    // `localhost`, but the failure — `docker run` going to the network instead
    // of the image just loaded — is bad enough to be worth two lines.
    if repo == "localhost" {
        return Ok("heph_localhost".to_string());
    }
    Ok(repo)
}

/// Connect to the daemon the docker CLI would use.
///
/// `bollard` honours `$DOCKER_HOST` and otherwise assumes
/// `/var/run/docker.sock`. That is wrong on any machine using a docker
/// *context* — OrbStack, Colima, Rancher, a rootless Podman — where the default
/// socket is often a stale Docker Desktop one that accepts the connection and
/// then never answers. The symptom is not an error but a two-minute hang, so
/// this reads the current context's endpoint the way the CLI does.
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
/// Read from `~/.docker` rather than shelled out to: `docker context inspect`
/// is a process spawn on a path that runs for every load, and the file is the
/// same thing the CLI reads.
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
/// Taking the ref's word for it alone would not do: an explicit `tag` is a name
/// anyone moves, and a stale one must be loaded over.
///
/// One state a load would repair and a skip leaves: on the containerd store,
/// an image record whose layer blobs were removed out of band (e.g. pulled back
/// from a registry after a `docker rmi`). It still runs, since its snapshots
/// are there; only a `docker save` or `push` of it would fail. Accepted: the
/// check exists to make the common rerun cheap, not to audit the content store.
///
/// The check is only a shortcut, so an answer it cannot read is "not held" and
/// the load goes ahead: the ref missing (404) is the ordinary "not loaded yet",
/// and any other response — a socket proxy refusing the inspect, a broken
/// record a load would overwrite — must not fail a run that would have loaded
/// fine. Only a daemon that cannot be reached is an error, since the upload
/// would fail the same way after converting the whole image.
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
    // The daemon narrates the load and names what it loaded; that name is
    // the only reliable handle on the new image. Its id is not the config
    // digest under the containerd image store, so guessing gets a 404.
    let mut narration = String::new();
    while let Some(item) = stream.next().await {
        let info = item.context("load image into the docker daemon")?;
        // A rejected image arrives in-band, as a frame on an otherwise
        // successful stream — not as a transport error.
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

    // Tag explicitly rather than trusting `manifest.json`'s `RepoTags`: with
    // both an `index.json` and a `manifest.json` in the archive, a
    // containerd-backed daemon takes the OCI path and ignores RepoTags,
    // leaving a `<none>:<none>` image the user cannot run.
    //
    // The two halves are handed over as `parse` separated them, never
    // re-split out of `image`: the last `:` of `localhost:5000/app` is a
    // registry port, and splitting there would tag a repository called
    // `localhost` with `5000/app`.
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
/// environment, and there is no host binary left to point anywhere.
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

        // Only the half the BUILD file left out is derived. `docker_repo` is
        // reached only when it named no repository at all — which is what makes
        // its "name the repository yourself" advice something the user can act
        // on, rather than a way out that fails identically.
        //
        // A `tag` holding a `${read://…}` names its repository too, or not,
        // only once it has a value, so both halves wait for the run.
        let r#ref = match spec.tag {
            Some(r)
                if hcore::template::check_field_kinds(&"tag", r.raw(), &super::REF_KINDS)
                    .with_context(|| addr.format())? =>
            {
                LoadRef::Read(r)
            }
            Some(r) => {
                let (repo, tag) = split_ref(r.raw())?;
                LoadRef::Literal { repo, tag }
            }
            None => LoadRef::Literal {
                repo: docker_repo(&image_ref.r#ref)?,
                tag: None,
            },
        };

        let ref_out = ws_path(addr.package.as_str(), &format!("{}.ref", addr.name));
        let def = OciLoadDef {
            r#ref,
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
        let path = dep_single_file(&req, IMAGE_ORIGIN)?;
        let layout =
            Layout::read(&path).with_context(|| format!("read the image to load from {path:?}"))?;

        // A daemon tag holds one image, so pick the instance here rather than
        // handing the daemon a manifest list it may or may not understand.
        let (manifest, manifest_digest) = super::select_platform(&layout, &def.platform)?;

        // `parse` settled the repository and, if the BUILD file gave one, the
        // tag. A derived tag can only be filled in here: `hashin` is the engine's
        // answer, computed after `parse` has run.
        let (repo, tag) = def.ref_halves(&req.request)?;
        let tag = tag.as_deref().unwrap_or(req.request.hashin);
        let image = format!("{repo}:{tag}");

        let docker = connect_daemon()?;
        // The run is uncached, so a rerun lands here with the image usually
        // already in the daemon under this very ref. Converting and uploading
        // it again costs a full copy of the image twice over (the archive on
        // disk, then the socket) plus the daemon re-reading every layer: tens
        // of seconds for a large image, to change nothing.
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
                &repo,
                tag,
            )
            .await?;
        }

        // Written only once the tag is in the daemon: the output is a promise
        // that this ref resolves, and a file naming an image that failed to tag
        // would send whoever reads it at nothing.
        //
        // The ref, not the digest. `repo:tag` is what the daemon was just told;
        // it resolves on any daemon, whichever image store it runs. A
        // digest-pinned `repo@sha256:…` would only resolve under the containerd
        // image store — a `docker load` leaves `RepoDigests` empty on the
        // classic one, so `docker run` would go to a registry for an image that
        // is already local. Immutability is not lost by taking the ref: with no
        // explicit `tag` it is content-addressed already.
        let ref_path = req.sandbox_pkg_dir.join(basename(&def.ref_out)?);
        tokio::fs::write(&ref_path, &image)
            .await
            .with_context(|| format!("write the loaded image ref to {ref_path:?}"))?;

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

    /// The repository and tag `parse` split a literal `tag` (or none) into.
    fn literal(resp: &ParseResponse) -> (&str, Option<&str>) {
        match &resp.target_def.def::<OciLoadDef>().r#ref {
            LoadRef::Literal { repo, tag } => (repo, tag.as_deref()),
            LoadRef::Read(raw) => panic!("a computed tag {:?}, not a literal", raw.raw()),
        }
    }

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

    /// A tag is a name anyone moves: one pointing at another image is loaded
    /// over, never trusted because the name matches.
    #[test]
    fn a_ref_naming_another_image_is_not_held() {
        assert!(!held(inspected(Some("sha256:0the"))).expect("answer"));
        assert!(!held(inspected(None)).expect("answer"));
    }

    /// The check is a shortcut: the ref missing, or any answer the daemon
    /// gives that is not the image (a proxy refusing the inspect, a broken
    /// record), means load — never a failed run that would have loaded fine.
    #[test]
    fn an_unreadable_answer_is_not_held() {
        for status in [404, 403, 500] {
            assert!(!held(daemon_error(status)).expect("answer"), "{status}");
        }
    }

    /// A daemon that cannot be reached fails here, naming the ref, rather
    /// than after converting the whole image for an upload that fails the same
    /// way.
    #[test]
    fn an_unreachable_daemon_is_an_error_naming_the_ref() {
        let err = held(Err(bollard::errors::Error::RequestTimeoutError))
            .expect_err("a timeout is not an answer");
        assert!(format!("{err:#}").contains("app:dev"), "{err:#}");
    }

    /// An implicit load records a concrete instance, so a multi-arch archive
    /// resolves the same way on every host — and at all on macOS.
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

        // A single component can never be read as a registry host — which is
        // the reason for joining with `_` rather than keeping the `/` path. A
        // `.` in the first component of a *path* makes docker treat it as a
        // hostname and `docker run` goes to the network.
        assert_eq!(repo("//example.com/svc:img"), "example-com_svc_img");
        // `localhost` is a host by name alone, but only when it is the whole
        // first component — which after joining it no longer is.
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

    /// A name with nothing a repository can hold fails in `parse`, naming the
    /// way out — not later, from the daemon, as a reference-format error.
    #[test]
    fn an_unrepresentable_name_is_a_build_file_error() {
        let addr = parse_addr("//app:___").expect("addr");
        let err = format!("{:#}", docker_repo(&addr).expect_err("unrepresentable"));
        assert!(err.contains("`tag = \"my-app\"`"), "got: {err}");
    }

    /// …and taking the way out it names has to actually work. A repository is
    /// only derived when the BUILD file supplies none, so naming one rescues an
    /// image target whose address holds no legal repository name.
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
        assert_eq!(literal(&resp).0, "my-app");
    }

    /// `tag` is optional now: one is derived, so an `oci_load` without it is a
    /// complete target rather than one that leaves a dangling `<none>:<none>`.
    #[tokio::test]
    async fn parse_needs_no_tag() {
        let resp = parse(
            "//app:load",
            cfg(&[("image", Value::String(":img".to_string()))]),
        )
        .await;
        assert_eq!(
            literal(&resp),
            ("app_img", None),
            "the repo follows the image, not the load"
        );
    }

    /// A `tag` with no tag in it names the *repository* and leaves the tag
    /// derived — the half a BUILD file has an opinion about, without giving up
    /// the half it should not be writing by hand.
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
            let (repo, tag) = literal(&resp);
            assert_eq!(repo, r, "the repository is carried through as written");
            assert!(tag.is_none(), "{r} names no tag, so it stays derived");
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

    /// Halves that cannot be tagged are BUILD-file errors, named at parse rather
    /// than rejected by the daemon after the image has already been loaded.
    #[test]
    fn a_ref_that_cannot_be_tagged_is_rejected() {
        for r in ["", ":dev", "app:", "app@sha256:abc"] {
            let Err(err) = split_ref(r) else {
                panic!("{r:?} names no image the daemon can tag; it must be rejected");
            };
            assert!(format!("{err:#}").contains("`tag`"), "{r:?}: {err:#}");
        }
    }

    /// The tag is part of the def: naming the image differently is a different
    /// action, and `oci_load` is uncached precisely because its effect is on the
    /// daemon.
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
    /// repository — the whole point is that the name says what it is.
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
        assert_eq!(literal(&a).0, "svc_api_img");
        assert_eq!(literal(&b).0, "svc_web_img");
    }

    /// The ref the image was tagged with is the target's output. Without it the
    /// derived tag — an input hash — is knowable from the graph but not by hand,
    /// so nothing downstream can name the image that was just loaded.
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

    /// The output file is named after the *load* target, not the image — two
    /// loads of one image in a package would otherwise write to one path and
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

    /// Handing skopeo the `digest` group would give it a text file where it
    /// expects an archive.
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

    /// A literal `tag`, each shape of it, hashes as it did when it was a plain
    /// string: pinned at the commit before it became deferrable, so an
    /// upgrade moves no load's key. Its serialized def is pinned too: that is
    /// what crosses to a cdylib and what an older host deserializes.
    #[tokio::test]
    async fn a_literal_tag_keeps_its_def_hash() {
        let mut got = Vec::new();
        let mut json = Vec::new();
        for tag in [None, Some("app"), Some("localhost:5000/app:dev")] {
            let mut pairs = vec![
                ("image", Value::String(":img".to_string())),
                ("platform", Value::String("linux/amd64".to_string())),
            ];
            if let Some(t) = tag {
                pairs.push(("tag", Value::String(t.to_string())));
            }
            let resp = parse("//app:load", cfg(&pairs)).await;
            json.push(
                serde_json::to_string(resp.target_def.def::<OciLoadDef>()).expect("serialize"),
            );
            got.push(String::from_utf8(resp.target_def.hash).expect("utf-8 hash"));
        }
        assert_eq!(got, LITERAL_TAG_DEF_HASHES);
        assert_eq!(json, LITERAL_TAG_DEF_JSON);
    }

    /// A def crosses to a cdylib as JSON: each shape comes back as itself, and
    /// a def holding both a computed `tag` and a literal ref, which `parse`
    /// never writes, is refused rather than run with one half guessed.
    #[tokio::test]
    async fn a_load_def_round_trips_and_refuses_both_refs() {
        for json in LITERAL_TAG_DEF_JSON {
            let def: OciLoadDef = serde_json::from_str(json).expect("literal");
            assert!(matches!(def.r#ref, LoadRef::Literal { .. }), "{json}");
            assert_eq!(serde_json::to_string(&def).expect("serialize"), json);
        }
        let read = r#"{"tag":null,"repo":"","platform":"linux/amd64","ref_out":"app/load.ref","tag_read":"${read://app:ref}"}"#;
        let resp = parse(
            "//app:load",
            cfg(&[
                ("image", Value::String(":img".to_string())),
                ("platform", Value::String("linux/amd64".to_string())),
                ("tag", Value::String("${read://app:ref}".to_string())),
            ]),
        )
        .await;
        assert_eq!(
            serde_json::to_string(resp.target_def.def::<OciLoadDef>()).expect("serialize"),
            read
        );
        let def: OciLoadDef = serde_json::from_str(read).expect("computed");
        assert_eq!(def.r#ref, LoadRef::Read(Deferred::new("${read://app:ref}")));

        for both in [
            r#"{"tag":null,"repo":"app","platform":"linux/amd64","ref_out":"app/load.ref","tag_read":"${read://app:ref}"}"#,
            r#"{"tag":"dev","repo":"","platform":"linux/amd64","ref_out":"app/load.ref","tag_read":"${read://app:ref}"}"#,
        ] {
            let err = serde_json::from_str::<OciLoadDef>(both).err().expect(both);
            assert!(
                err.to_string()
                    .contains("holds both a computed `tag` \"${read://app:ref}\" and a literal"),
                "{err}"
            );
        }
    }

    /// Serialized at ecd5bf38b, before the def modelled a computed `tag` as a
    /// variant of its own.
    const LITERAL_TAG_DEF_JSON: [&str; 3] = [
        r#"{"tag":null,"repo":"app_img","platform":"linux/amd64","ref_out":"app/load.ref"}"#,
        r#"{"tag":null,"repo":"app","platform":"linux/amd64","ref_out":"app/load.ref"}"#,
        r#"{"tag":"dev","repo":"localhost:5000/app","platform":"linux/amd64","ref_out":"app/load.ref"}"#,
    ];

    /// Computed at 5e7708d51, before `tag` was deferrable.
    const LITERAL_TAG_DEF_HASHES: [&str; 3] =
        ["3306093629ebdffd", "bf76492ddb880dfb", "bb018cf0083179d6"];

    async fn parse_tag(tag: &str) -> anyhow::Result<ParseResponse> {
        Driver::new()
            .parse(
                parse_req(
                    "//app:load",
                    cfg(&[
                        ("image", Value::String(":img".to_string())),
                        ("tag", Value::String(tag.to_string())),
                    ]),
                ),
                &StdCancellationToken::new(),
            )
            .await
    }

    /// `tag` takes `${read://…}`, beside text, and its text moves the def
    /// hash; a runtime read or any other `${…}` is refused, naming the field.
    #[tokio::test]
    async fn tag_takes_reads_and_refuses_anything_else() {
        let a = parse_tag("app:${read://app:v}").await.expect("a read");
        let b = parse_tag("app:${read://app:w}").await.expect("another");
        assert_ne!(a.target_def.hash, b.target_def.hash);

        let err = format!(
            "{:#}",
            parse_tag("app:${runtime_read://app:v}")
                .await
                .err()
                .expect("refused")
        );
        assert!(
            err.contains("`tag` holds `${runtime_read://app:v}`")
                && err.contains("a label, never a selector"),
            "{err}"
        );
        for bad in ["${src://app:v}", "${resource:cpu}"] {
            let err = format!(
                "{:#}",
                parse_tag(&format!("app:{bad}"))
                    .await
                    .err()
                    .expect("refused")
            );
            assert!(err.contains(&format!("`tag` holds `{bad}`")), "{err}");
        }
    }

    /// At run a computed `tag` is split as a literal one is at parse: a
    /// repository alone keeps the derived tag, and a value that cannot be a
    /// ref fails naming the field's text.
    #[tokio::test]
    async fn a_read_tag_is_resolved_and_split_at_run() {
        let resp = parse_tag("${read://app:ref}").await.expect("parse");
        let target = resp.target_def;
        let def = target.def_de::<OciLoadDef>();
        let id = "r".to_string();
        let halves = |value: &str| {
            let mut req = hplugin::driver::RunRequest::new(&id, &target, std::path::PathBuf::new());
            req.deferred = std::collections::BTreeMap::from([(
                "${read://app:ref}".to_string(),
                hplugin::driver::DeferredValue::Ready(value.to_string()),
            )]);
            def.ref_halves(&req)
        };
        assert_eq!(
            halves("localhost:5000/app:dev").expect("ref"),
            ("localhost:5000/app".to_string(), Some("dev".to_string()))
        );
        assert_eq!(halves("app").expect("repo"), ("app".to_string(), None));
        let err = format!("{:#}", halves("app@sha256:00").expect_err("digest"));
        assert!(
            err.contains(r#"`tag` "${read://app:ref}" resolved to "app@sha256:00""#),
            "{err}"
        );
        // Empty: nothing to drop, so not the literal's "drop it" advice.
        let err = format!("{:#}", halves("").expect_err("empty"));
        assert!(
            err.contains(r#"`tag` "${read://app:ref}" resolved to "", which names no repository"#)
                && !err.contains("drop it"),
            "{err}"
        );
    }
}
