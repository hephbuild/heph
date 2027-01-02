//! Registry transport, in-process.
//!
//! `oci_push` and `oci_pull` speak the OCI distribution protocol directly
//! ([`oci_client`], maintained by the ORAS project). They do not run `skopeo`,
//! because a stock Mac does not have it.
//!
//! So this module also does two things that `skopeo` would do:
//! - It resolves credentials: from a target's declared `credentials`, or from
//!   `~/.docker/config.json` and the `docker-credential-*` helpers when the
//!   target declares none (see [`super::auth`]).
//! - It pushes a manifest list instead of a single image when the layout holds
//!   more than one platform.
//!
//! It also has the manifest-only operations on an image already in a registry:
//! a lookup ([`manifest_ref`], for `oci_exists`) and a retag ([`tag`], for
//! `oci_tag`).

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use oci_client::client::{Certificate, CertificateEncoding, ClientConfig, ClientProtocol};
use oci_client::manifest::OciImageIndex;
use oci_client::{Client, Reference};

use super::archive::{self, Blob, Layout};
use super::auth::RegistryCredentials;
use super::retry::{GaveUp, with_retry};
use hcore::hasync::retry::Retry;

/// A blob as one request body, without copying a file-backed blob onto the heap.
///
/// A file is memory-mapped, not read, because a layer can be gigabytes. The page
/// cache backs a mapping: pages are loaded as the request body is written, and
/// the kernel can drop them again when memory is short. So a layer's size does
/// not become the driver's resident heap.
pub(super) fn blob_body(blob: &Blob) -> anyhow::Result<bytes::Bytes> {
    let (path, offset, len) = match blob {
        // Manifests and configs: kilobytes, already in memory.
        Blob::Bytes(b) => return Ok(bytes::Bytes::from(b.clone())),
        Blob::File(path) => (path, 0, blob.len()?),
        Blob::FileRange { path, offset, len } => (path, *offset, *len),
    };
    if len == 0 {
        return Ok(bytes::Bytes::new());
    }
    let file = std::fs::File::open(path).with_context(|| format!("open blob file {path:?}"))?;
    let len = usize::try_from(len).with_context(|| format!("blob {path:?} is {len} bytes"))?;
    // SAFETY: a mapping is only sound while nothing truncates or rewrites the
    // file under it. This file is a content-addressed blob in the sandbox this
    // driver owns. It is a layer staged by `oci_image`, a pulled blob renamed
    // into place once complete, an `oci-archive` input, or the docker-format
    // archive that `oci_load` wrote and closed before handing it to the daemon.
    // Nothing writes to it for the length of the push or the load.
    let map = unsafe {
        memmap2::MmapOptions::new()
            .offset(offset)
            .len(len)
            .map(&file)
    }
    .with_context(|| format!("map blob file {path:?} ({len} bytes at {offset})"))?;
    Ok(bytes::Bytes::from_owner(map))
}

/// Upload one blob in a single request: POST to open the upload, then one PUT
/// carrying the whole body.
///
/// This is not the chunked upload (a PATCH per chunk, then PUT). Google Artifact
/// Registry answers a PATCH with a `Location` that refuses the next PATCH with
/// 405, so a chunked push of a blob over one chunk fails there. A monolithic
/// upload sends no PATCH, and every registry must accept it.
///
/// A retry starts the upload over, POST included: the body is mapped once and
/// shared by every attempt.
async fn push_blob(
    client: &Client,
    reference: &Reference,
    blob: &Blob,
    digest: &str,
    retry: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let body = blob_body(blob)?;
    with_retry(retry, ctoken, "push blob", || async {
        if body.is_empty() {
            // `push_blob` refuses an empty body (`PushNoDataError`). An empty
            // stream with a declared size of 0 is the same POST and the
            // closing PUT, with `Content-Length: 0` and nothing in between.
            // `oci-client` needs the size: with `use_monolithic_push` it is the
            // value of that header.
            client
                .push_blob_stream(reference, futures::stream::empty(), digest, Some(0))
                .await
        } else {
            client.push_blob(reference, body.clone(), digest).await
        }
    })
    .await?;
    Ok(())
}

/// Build a client for `insecure` (plain HTTP / self-signed) or the default TLS.
///
/// Each client gets its own copy of the added roots. `ClientConfig` wants to own them,
/// and a client keeps its sign-ins, so targets with different credentials cannot share
/// one.
fn client(insecure: bool) -> Client {
    let roots = ca_roots::client::roots().iter().map(|cert| Certificate {
        encoding: CertificateEncoding::Der,
        data: cert.to_vec(),
    });
    Client::new(ClientConfig {
        extra_root_certificates: roots.collect(),
        protocol: if insecure {
            ClientProtocol::Http
        } else {
            ClientProtocol::Https
        },
        accept_invalid_certificates: insecure,
        // With this set, the client's `push_blob` is a POST and one PUT. See
        // `push_blob` in this module for why.
        use_monolithic_push: true,
        ..Default::default()
    })
}

/// Push every image in `layout` to `reference`, and a manifest list when there
/// is more than one.
///
/// Returns the digest the registry stored it under. The `digest` output group of
/// `docker_build` holds the same value, so a caller can compare them.
///
/// Every request a registry turns away for now (a rate limit, an unavailable
/// gateway) is retried as `retry` says; see [`super::retry`].
pub(crate) async fn push_layout(
    layout: &Layout,
    reference: &str,
    insecure: bool,
    creds: &RegistryCredentials<'_>,
    retry: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<String> {
    let reference: Reference = reference
        .parse()
        .with_context(|| format!("parse image reference {reference:?}"))?;
    let client = client(insecure);
    let auth = authenticate(
        &client,
        &reference,
        creds,
        &[oci_client::RegistryOperation::Push],
    )
    .await?;

    let manifests = layout.manifests()?;
    anyhow::ensure!(
        !manifests.is_empty(),
        "the image layout holds no manifests; there is nothing to push"
    );

    let mut entries = Vec::new();
    for (manifest, platform, digest) in &manifests {
        // Blobs first: a manifest naming a blob the registry does not have is
        // rejected. `blob_exists` makes a re-push of an unchanged image cheap,
        // because the registry already has every layer.
        let mut blobs = vec![manifest.config.digest.clone()];
        blobs.extend(manifest.layers.iter().map(|l| l.digest.clone()));
        for digest in blobs {
            // Present: there is nothing to upload. Not there, or the check
            // failed: upload, and report what the upload answers. Rate-limited
            // on every attempt: an error, because the registry would refuse the
            // upload the same way.
            let exists = with_retry(retry, ctoken, "check blob", || {
                client.blob_exists(&reference, &digest)
            })
            .await;
            match exists {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) if e.is::<GaveUp>() => {
                    return Err(e.context(format!("check whether blob {digest} is there")));
                }
                Err(e) => tracing::debug!(%digest, error = ?e, "blob check failed; uploading"),
            }
            push_blob(
                &client,
                &reference,
                layout.blob(&digest)?,
                &digest,
                retry,
                ctoken,
            )
            .await
            .with_context(|| format!("push blob {digest}"))?;
        }

        // The layout's own bytes, not a re-serialization: a registry digests
        // exactly what it receives, and serde will not reproduce byte-for-byte
        // what buildx wrote (key order, spacing). Re-encoding gets
        // DIGEST_INVALID.
        let raw = layout.blob_bytes(digest)?;
        let content_type = manifest
            .media_type
            .clone()
            .unwrap_or_else(|| oci_client::manifest::OCI_IMAGE_MEDIA_TYPE.to_string())
            .parse()
            .context("manifest media type")?;
        with_retry(retry, ctoken, "push manifest", || {
            client.push_manifest_raw(&reference, raw.clone(), Clone::clone(&content_type))
        })
        .await
        .context("push image manifest")?;
        entries.push((platform.clone(), digest.clone(), raw.len() as i64));
    }

    // One image: its manifest is what the tag points at. More than one: the tag
    // has to point at a list, or a puller on the other architecture finds
    // nothing.
    if entries.len() == 1 {
        return Ok(entries.remove(0).1);
    }

    // Built from what was actually pushed, not from the layout's own top-level
    // entries: for a buildx multi-platform image those point at a *nested*
    // index, and a list naming a digest the registry never received is rejected
    // with MANIFEST_BLOB_UNKNOWN.
    let manifests = entries
        .into_iter()
        .map(|(platform, digest, size)| archive::image_manifest_entry(digest, size, platform))
        .collect();

    let index = archive::oci_index(manifests);
    with_retry(retry, ctoken, "push manifest list", || {
        client.push_manifest_list(&reference, &auth, index.clone())
    })
    .await
    .context("push manifest list")
}

/// `reference` in full, the way the push addressed it: registry, repository and
/// tag, with the tag the registry assumed (`latest`) written out when none was
/// given, Docker Hub shorthand expanded, and a digest kept when there was one.
pub(crate) fn full_ref(reference: &str) -> anyhow::Result<String> {
    let reference: Reference = reference
        .parse()
        .with_context(|| format!("parse image reference {reference:?}"))?;
    Ok(reference.whole())
}

/// `<registry>/<repository>@<digest>`: the ref with its tag replaced by the
/// digest that the registry served.
///
/// Built from the parsed registry and repository, not by editing the user's
/// string. `alpine:3.20` and `docker.io/library/alpine:3.20` name one image, and
/// only the expanded form is unambiguous to paste back into `src`.
fn pinned_ref(reference: &Reference, digest: &str) -> String {
    // `registry()` keeps the spelling the BUILD file used, and expands Docker
    // Hub shorthand to `docker.io`. `resolve_registry()` gives the API endpoint
    // (`index.docker.io`), which a user does not expect in a reference.
    format!(
        "{}/{}@{}",
        reference.registry().trim_end_matches('/'),
        reference.repository(),
        digest
    )
}

/// The manifest types every manifest request accepts: an image or a list, OCI or
/// Docker.
///
/// All four, always. A registry answers with the type it stored when the client
/// accepts it, and converts otherwise: Docker Hub serves a manifest *list* as the
/// one instance it picks when the list type is missing from `Accept`. A tag copy
/// that took that instance would retag one platform of a multi-platform image.
const MANIFEST_TYPES: &[&str] = &[
    oci_client::manifest::OCI_IMAGE_INDEX_MEDIA_TYPE,
    oci_client::manifest::IMAGE_MANIFEST_LIST_MEDIA_TYPE,
    oci_client::manifest::OCI_IMAGE_MEDIA_TYPE,
    oci_client::manifest::IMAGE_MANIFEST_MEDIA_TYPE,
];

/// Whether `e` is the registry saying the manifest or the repository is not
/// there, as opposed to any other failure.
///
/// A 401 or 403 is not "missing". Many registries answer an identity that cannot
/// read a repository that way, whether the repository exists or not. If that
/// counted as missing, an expired credential would report a published image as
/// missing.
///
/// Two answers count:
/// - A bare 404 (`ServerError`, a body that is not an error envelope).
/// - An error envelope in which every code says "unknown". The client turns any
///   failed response with an envelope into `RegistryError`, which does not carry
///   the HTTP status, so only the codes classify an envelope.
fn is_not_found(e: &oci_client::errors::OciDistributionError) -> bool {
    use oci_client::errors::{OciDistributionError as E, OciErrorCode as C};
    match e {
        E::ServerError { code: 404, .. } => true,
        E::RegistryError { envelope, .. } => {
            !envelope.errors.is_empty()
                && envelope.errors.iter().all(|err| {
                    matches!(err.code, C::ManifestUnknown | C::NameUnknown | C::NotFound)
                })
        }
        _ => false,
    }
}

/// Whether the registry refused the request's identity, anywhere in `err`'s
/// chain. It never reads the error's text. These count:
/// - A 401 or 403 the client typed (`UnauthorizedError`, a `ServerError` or an
///   HTTP status of 401 or 403).
/// - An error envelope whose codes say `UNAUTHORIZED` or `DENIED`. The client
///   keeps no status beside an envelope, so only the codes are typed.
/// - A token exchange the auth endpoint refused (`AuthenticationFailure`, which
///   the client raises for that answer alone).
pub(crate) fn is_refused(err: &anyhow::Error) -> bool {
    use oci_client::errors::{OciDistributionError as E, OciErrorCode as C};
    err.chain().any(|e| match e.downcast_ref::<E>() {
        Some(E::UnauthorizedError { .. } | E::AuthenticationFailure(_)) => true,
        Some(E::ServerError { code, .. }) => matches!(code, 401 | 403),
        Some(E::RegistryError { envelope, .. }) => envelope
            .errors
            .iter()
            .any(|err| matches!(err.code, C::Unauthorized | C::Denied)),
        Some(E::RequestError(r)) => r.status().is_some_and(|s| matches!(s.as_u16(), 401 | 403)),
        _ => false,
    })
}

/// Authenticate `client` for each of `ops` on `reference`'s repository, up
/// front, and return the credential resolved for its registry.
///
/// The manifest calls authenticate on their own, but they ignore a failed token
/// exchange and go on anonymously. A rejected credential then comes back as a
/// 401. From a registry that hides private repositories it comes back as a 404,
/// which [`manifest_ref`] would report as a missing image. With the exchange
/// done first, a refused token request is an error that says so. A registry that
/// challenges with Basic has no exchange: it checks the credential on the
/// request itself, which then fails with a 401.
///
/// A caller names every operation it makes a request for. The client caches a
/// token per operation. It fetches the token of an operation not named here
/// when it needs it, and ignores a failure.
async fn authenticate(
    client: &Client,
    reference: &Reference,
    creds: &RegistryCredentials<'_>,
    ops: &[oci_client::RegistryOperation],
) -> anyhow::Result<oci_client::secrets::RegistryAuth> {
    let auth = creds.resolve(reference.resolve_registry()).await?;
    for &op in ops {
        client
            .auth(reference, &auth, op)
            .await
            .with_context(|| format!("authenticate to {}", reference.resolve_registry()))?;
    }
    Ok(auth)
}

/// What a lookup found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The pinned reference (`registry/repository@digest`, see [`pinned_ref`])
    /// of the manifest.
    Found(String),
    /// The registry says there is no such manifest or repository; holds what
    /// it answered, for the error the caller writes.
    Missing(String),
}

/// Look up the manifest `reference` names.
///
/// A `HEAD` on the manifest: nothing is downloaded when the registry sends the
/// digest header, which every mainstream one does. Any failure other than "not
/// found" (see [`is_not_found`]) is an error, never [`Lookup::Missing`].
pub(crate) async fn manifest_ref(
    reference: &str,
    insecure: bool,
    creds: &RegistryCredentials<'_>,
) -> anyhow::Result<Lookup> {
    let reference: Reference = reference
        .parse()
        .with_context(|| format!("parse image reference {reference:?}"))?;
    let client = client(insecure);
    let auth = authenticate(
        &client,
        &reference,
        creds,
        &[oci_client::RegistryOperation::Pull],
    )
    .await?;
    match client.fetch_manifest_digest(&reference, &auth).await {
        Ok(digest) => Ok(Lookup::Found(pinned_ref(&reference, &digest))),
        Err(e) if is_not_found(&e) => {
            tracing::debug!(%reference, error = %e, "the registry has no such manifest");
            Ok(Lookup::Missing(e.to_string()))
        }
        Err(e) => Err(e).with_context(|| format!("look up the manifest of {reference}")),
    }
}

/// The media type to push a manifest's bytes back as.
///
/// Its own `mediaType` when it has one, which Docker manifests always do and
/// OCI ones should. Without it the OCI image spec tells the two shapes apart
/// by `manifests`, which only an index has.
fn manifest_media_type(raw: &[u8]) -> anyhow::Result<String> {
    #[derive(serde::Deserialize)]
    struct Shape {
        #[serde(rename = "mediaType")]
        media_type: Option<String>,
        manifests: Option<serde::de::IgnoredAny>,
    }
    let shape: Shape = serde_json::from_slice(raw).context("parse the manifest")?;
    Ok(match (shape.media_type, shape.manifests) {
        (Some(t), _) => t,
        (None, Some(_)) => oci_client::manifest::OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
        (None, None) => oci_client::manifest::OCI_IMAGE_MEDIA_TYPE.to_string(),
    })
}

/// Point each of `tags` in `reference`'s repository at the manifest `reference`
/// names, and return its pinned reference (see [`pinned_ref`]).
///
/// The manifest's own bytes are pushed back under each tag, unchanged, so every
/// tag resolves to the same digest. A re-serialized manifest would get a new
/// one. Nothing else is sent: the blobs and, for a list, the per-platform
/// manifests are already in the repository. So a tag can only be added in the
/// repository the image is in.
///
/// A tag that already exists is moved, with no message. A tag that already
/// points at the manifest is not written: `oci_tag` runs every time, and
/// registries rate-limit writes the most (ECR's `PutImage`). The tags move one
/// `PUT` at a time, so a failure partway leaves the earlier ones moved. The error
/// names them, and a re-run moves the rest.
///
/// Every request a registry turns away for now (a rate limit, an unavailable
/// gateway) is retried as `retry` says; see [`super::retry`].
pub(crate) async fn tag(
    reference: &str,
    tags: &[String],
    insecure: bool,
    creds: &RegistryCredentials<'_>,
    retry: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<String> {
    let reference: Reference = reference
        .parse()
        .with_context(|| format!("parse image reference {reference:?}"))?;
    let client = client(insecure);
    // Pull is for the manifest fetch, push for the tags. Both are named here,
    // because the client ignores a refused token for an operation not named.
    let auth = authenticate(
        &client,
        &reference,
        creds,
        &[
            oci_client::RegistryOperation::Pull,
            oci_client::RegistryOperation::Push,
        ],
    )
    .await?;

    let pulled = with_retry(retry, ctoken, "pull manifest", || {
        client.pull_manifest_raw(&reference, &auth, MANIFEST_TYPES)
    })
    .await;
    let (raw, digest) = match pulled {
        Ok(found) => found,
        Err(e) if e.downcast_ref().is_some_and(is_not_found) => anyhow::bail!(
            "{reference} is not in the registry, so there is nothing to tag: push it first ({e})"
        ),
        Err(e) => return Err(e.context(format!("pull the manifest of {reference}"))),
    };
    let media_type =
        manifest_media_type(&raw).with_context(|| format!("read the manifest of {reference}"))?;
    let content_type = media_type
        .parse()
        .with_context(|| format!("manifest media type {media_type:?}"))?;

    // The tags that point at `digest` now, moved or already there.
    let mut done: Vec<&str> = Vec::with_capacity(tags.len());
    for tag in tags {
        let dest: Reference = format!("{}/{}:{tag}", reference.registry(), reference.repository())
            .parse()
            .with_context(|| format!("build the reference for tag {tag:?}"))?;
        let context = || {
            if done.is_empty() {
                format!("move tag {tag} to {digest}")
            } else {
                format!(
                    "move tag {tag} to {digest} (already moved: {}; a re-run moves the rest)",
                    done.join(", ")
                )
            }
        };
        if points_at(&client, &dest, &auth, &digest, retry, ctoken)
            .await
            .with_context(context)?
        {
            tracing::debug!(%dest, %digest, "tag already points at the manifest; not written");
            done.push(tag);
            continue;
        }
        with_retry(retry, ctoken, "push manifest", || {
            client.push_manifest_raw(&dest, raw.clone(), Clone::clone(&content_type))
        })
        .await
        .with_context(context)?;
        done.push(tag);
    }
    Ok(pinned_ref(&reference, &digest))
}

/// Whether `dest` already resolves to `digest`, from the registry's
/// `Docker-Content-Digest`. The request is a `HEAD`, which registries limit far
/// less than a write.
///
/// `false` when the tag is not there or the check failed: the caller then
/// writes, and reports what the write answers. Rate-limited on every attempt is
/// an error, because the registry would refuse the write the same way.
async fn points_at(
    client: &Client,
    dest: &Reference,
    auth: &oci_client::secrets::RegistryAuth,
    digest: &str,
    retry: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<bool> {
    match with_retry(retry, ctoken, "check tag", || {
        client.fetch_manifest_digest(dest, auth)
    })
    .await
    {
        Ok(current) => Ok(current == digest),
        Err(e) if e.is::<GaveUp>() => Err(e.context(format!("check where {dest} points"))),
        Err(e) => {
            if !e.downcast_ref().is_some_and(is_not_found) {
                tracing::debug!(%dest, error = ?e, "could not read where the tag points; writing it");
            }
            Ok(false)
        }
    }
}

/// What a pull resolved to, beyond the bytes.
pub(crate) struct Pulled {
    pub index: OciImageIndex,
    pub blobs: super::archive::Blobs,
    /// See [`pinned_ref`], e.g. `cgr.dev/chainguard/static@sha256:…`.
    ///
    /// A tag can move, and heph keys a pull on the reference string. For a
    /// reproducible pull, a caller needs the digest the tag pointed at during
    /// this pull. This string can be pasted into `src` as it is.
    pub pinned_ref: String,
}

/// `work`'s result, or a `CancelledError` once `ctoken` fires. Dropping `work`
/// then is what stops its downloads and removes their temp files.
pub(crate) async fn until_cancelled<T>(
    work: impl Future<Output = T>,
    ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
) -> anyhow::Result<T> {
    tokio::select! {
        done = work => Ok(done),
        () = ctoken.cancelled() => Err(hplugin::error::CancelledError.into()),
    }
}

/// Pull the selected platforms of `reference` into an in-memory layout.
///
/// It reads the raw manifest and does not use `Client::pull`, which resolves a
/// multi-platform index against the client's own default platform. On an arm64
/// Mac that matches nothing in a `linux/*` index, and the caller cannot ask for
/// a platform, or for several.
pub(crate) async fn pull_layout(
    reference: &str,
    platforms: &super::pull::PlatformSelect,
    insecure: bool,
    blob_dir: &std::path::Path,
    creds: &RegistryCredentials<'_>,
) -> anyhow::Result<Pulled> {
    let reference: Reference = reference
        .parse()
        .with_context(|| format!("parse image reference {reference:?}"))?;
    let client = client(insecure);
    let auth = creds.resolve(reference.resolve_registry()).await?;

    let (raw, digest) = client
        .pull_manifest_raw(&reference, &auth, MANIFEST_TYPES)
        .await
        .with_context(|| format!("pull the manifest of {reference}"))?;

    let pinned_ref = pinned_ref(&reference, &digest);

    std::fs::create_dir_all(blob_dir)
        .with_context(|| format!("create the blob staging dir {blob_dir:?}"))?;
    sweep_partials(blob_dir);
    let mut blobs = super::archive::Blobs::new();

    // An index: choose among its instances. A bare manifest: there is nothing to
    // choose, and it does not say which platform it is for, so do not check.
    let entries = match serde_json::from_slice::<OciImageIndex>(&raw) {
        Ok(index) if !index.manifests.is_empty() => {
            blobs.insert(digest.clone(), Blob::Bytes(raw.to_vec()));
            select_entries(&index, platforms)?
        }
        _ => {
            let manifest: oci_client::manifest::OciImageManifest =
                serde_json::from_slice(&raw).context("parse image manifest")?;
            blobs.insert(digest.clone(), Blob::Bytes(raw.to_vec()));
            pull_blobs(&client, &reference, &[manifest], blob_dir, &mut blobs).await?;
            let index = archive::oci_index(vec![archive::image_manifest_entry(
                digest,
                raw.len() as i64,
                None,
            )]);
            return Ok(Pulled {
                index,
                blobs,
                pinned_ref,
            });
        }
    };

    let mut manifests = Vec::with_capacity(entries.len());
    for entry in &entries {
        let by_digest: Reference = format!(
            "{}/{}@{}",
            reference.resolve_registry(),
            reference.repository(),
            entry.digest
        )
        .parse()
        .context("build a digest reference")?;
        let (raw, _) = client
            .pull_manifest_raw(&by_digest, &auth, MANIFEST_TYPES)
            .await
            .with_context(|| format!("pull the manifest for {}", entry.digest))?;
        let manifest: oci_client::manifest::OciImageManifest =
            serde_json::from_slice(&raw).context("parse a platform's manifest")?;
        blobs.insert(entry.digest.clone(), Blob::Bytes(raw.to_vec()));
        manifests.push(manifest);
    }
    pull_blobs(&client, &reference, &manifests, blob_dir, &mut blobs).await?;

    let index = archive::oci_index(entries);
    Ok(Pulled {
        index,
        blobs,
        pinned_ref,
    })
}

/// The index entries the selection asks for, or an error naming what is on offer.
fn select_entries(
    index: &OciImageIndex,
    platforms: &super::pull::PlatformSelect,
) -> anyhow::Result<Vec<oci_client::manifest::ImageIndexEntry>> {
    let wanted = match platforms {
        super::pull::PlatformSelect::All => return Ok(index.manifests.clone()),
        super::pull::PlatformSelect::Only(wanted) => wanted,
    };

    let available: Vec<String> = index
        .manifests
        .iter()
        .filter_map(|e| e.platform.as_ref())
        .map(|p| format!("{}/{}", p.os, p.architecture))
        .collect();

    let mut out = Vec::new();
    for want in wanted {
        let (os, arch) = super::split_platform(want)?;
        let hit = index.manifests.iter().find(|e| {
            e.platform
                .as_ref()
                .is_some_and(|p| super::is_os_arch(p, os, arch))
        });
        match hit {
            Some(entry) => out.push(entry.clone()),
            // An error, because a layout without the platform fails much later,
            // in the build of a consumer.
            None => anyhow::bail!(
                "{want} is not published for this image (it has: {}). Pick one of those, or set \
                 `all_platforms = True` to take whatever the registry has.",
                available.join(", ")
            ),
        }
    }
    Ok(out)
}

/// Blobs one pull downloads at a time, over all its platforms. It is the default
/// of dockerd and containerd: enough that one large layer does not hold up the
/// rest, and few enough for a registry that rate-limits.
const BLOB_DOWNLOADS: usize = 3;

/// The write buffer of one blob download. Every write to a `tokio::fs::File`
/// goes through the blocking pool, so chunks are batched up to this size.
const BLOB_WRITE_BUFFER: usize = 1024 * 1024;

/// A `.partial` in the blob store older than this belongs to no live download: a
/// download that makes progress keeps advancing the file's mtime.
const PARTIAL_SWEEP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Remove the temp files of pulls killed before they could remove their own.
/// Best effort: one that stays costs disk, never a wrong pull.
fn sweep_partials(blob_dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(blob_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = path.extension().is_some_and(|e| e == "partial")
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > PARTIAL_SWEEP_AGE));
        if stale && let Err(e) = std::fs::remove_file(&path) {
            tracing::debug!(path = %path.display(), error = %e, "Cannot remove a stale partial blob");
        }
    }
}

/// Add the config and layers of `manifests` to `blobs`: from `blob_dir` if an
/// earlier pull left them there intact, else fetched straight to disk.
///
/// Each digest once: a base layer is the same blob for every architecture that
/// inherits it.
async fn pull_blobs(
    client: &Client,
    reference: &Reference,
    manifests: &[oci_client::manifest::OciImageManifest],
    blob_dir: &std::path::Path,
    blobs: &mut super::archive::Blobs,
) -> anyhow::Result<()> {
    use futures::{StreamExt as _, TryStreamExt as _};

    let wanted: std::collections::BTreeSet<String> = manifests
        .iter()
        .flat_map(|m| std::iter::once(&m.config).chain(&m.layers))
        .map(|d| &d.digest)
        .filter(|d| !blobs.contains_key(*d))
        .cloned()
        .collect();
    let mut pulls = futures::stream::iter(wanted)
        .map(|digest| pull_blob(client, reference, digest, blob_dir))
        .buffer_unordered(BLOB_DOWNLOADS);
    while let Some((digest, path)) = pulls.try_next().await? {
        blobs.insert(digest, Blob::File(path));
    }
    Ok(())
}

/// Whether `path` holds exactly the blob `digest` names.
///
/// Hashed every time: a name in the store is not proof (see [`pull_blob`]). A
/// file that fails, or cannot be read, is downloaded again and replaced.
///
/// So the store never changes a pull's bytes. It can make a pull succeed where an
/// empty store fails: when the registry serves the manifest, but has deleted a
/// layer that this machine has.
async fn holds_blob(path: &std::path::Path, digest: &str) -> bool {
    // The digest comes from the registry and names the file: one that is not
    // plain hex could point outside the store.
    let Some(want) = digest.strip_prefix("sha256:") else {
        return false;
    };
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let file = path.to_path_buf();
    let hashed = tokio::task::spawn_blocking(move || {
        hfetch::sha256_hex_of(std::fs::File::open(file)?).map(|(hex, _)| hex)
    })
    .await;
    match hashed {
        Ok(Ok(got)) if got == want => true,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
        other => {
            tracing::debug!(path = %path.display(), found = ?other, "Stored blob is not usable, downloading it again");
            false
        }
    }
}

/// Put one blob in `blob_dir`, and return its digest and where it is.
///
/// Streamed, not pulled into a `Vec<u8>`, which would hold a multi-gigabyte base
/// image in the plugin's memory before the first byte is written to disk.
async fn pull_blob(
    client: &Client,
    reference: &Reference,
    digest: String,
    blob_dir: &std::path::Path,
) -> anyhow::Result<(String, std::path::PathBuf)> {
    use futures::TryStreamExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::AsyncWriteExt as _;

    let path = blob_dir.join(digest.replace(':', "_"));
    if holds_blob(&path, &digest).await {
        tracing::debug!(digest, "Blob is already in the store");
        return Ok((digest, path));
    }
    // Written to a temp name and renamed, so an interrupted pull leaves no
    // truncated blob under a digest's name. It is not synced, so after a power
    // loss a file may not match its name, which is why `holds_blob` hashes.
    //
    // The temp name belongs to this download only. Every pull on the machine
    // shares `blob_dir`, and two pulls can write one layer at the same time.
    // With one temp name, the first to finish would rename the file that the
    // other is still writing. If `tmp` is dropped before the rename, the file is
    // removed.
    let (file, tmp) = tempfile::Builder::new()
        .prefix("pull-")
        .suffix(".partial")
        // The mode `File::create` asks for, before the umask. The default of
        // `tempfile` is 0600.
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(blob_dir)
        .with_context(|| format!("create a blob file in {blob_dir:?}"))?
        .into_parts();
    let mut file =
        tokio::io::BufWriter::with_capacity(BLOB_WRITE_BUFFER, tokio::fs::File::from_std(file));
    let mut stream = client
        .pull_blob_stream(reference, digest.as_str())
        .await
        .with_context(|| format!("pull blob {digest}"))?;
    while let Some(chunk) = stream
        .try_next()
        .await
        .with_context(|| format!("read blob {digest} from the registry"))?
    {
        file.write_all(&chunk)
            .await
            .with_context(|| format!("write blob {digest} to {:?}", &*tmp))?;
    }
    // A `tokio::fs::File` reports a failed write on the next call: without
    // this, a blob cut short by a full disk would look finished.
    file.flush()
        .await
        .with_context(|| format!("flush blob {digest} to {:?}", &*tmp))?;
    drop(file);
    tmp.persist(&path)
        .with_context(|| format!("move blob {digest} into place at {path:?}"))?;
    Ok((digest, path))
}

/// An in-memory registry speaking enough of the distribution protocol for the
/// manifest operations: `HEAD`/`GET`/`PUT` on `/v2/<repo>/manifests/<ref>`,
/// open, behind Basic auth, or behind a Bearer token exchange.
#[cfg(test)]
pub(crate) mod testreg {
    use sha2::Digest as _;
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    /// What the presented test credential answers, and the header it becomes.
    pub(crate) const BOT_ANSWER: &str = r#"{"Username":"bot","Secret":"s3cret-material"}"#;
    pub(crate) const BOT_BASIC: &str = "Basic Ym90OnMzY3JldC1tYXRlcmlhbA==";
    /// The same identity with the wrong secret: what an expired or rotated
    /// password looks like.
    pub(crate) const BOT_WRONG_ANSWER: &str = r#"{"Username":"bot","Secret":"stale"}"#;
    /// The token a bearer-mode registry's `/token` grants.
    pub(crate) const BEARER_TOKEN: &str = "mock-token";

    /// How the registry authenticates a request.
    #[derive(Clone, Copy)]
    enum Auth {
        Open,
        /// Every request carries this `Authorization`, or gets a 401 with a
        /// Basic challenge.
        Basic(&'static str),
        /// The token flow: `/v2/` challenges with `Bearer realm=…/token`,
        /// `/token` grants [`BEARER_TOKEN`] to a request carrying this Basic
        /// `Authorization` (and a 401 to anything else), and a manifest request
        /// needs `Bearer <token>`. A manifest read without it is a 404, as a
        /// registry that hides private repositories answers.
        Bearer(&'static str),
    }

    /// One request received.
    #[derive(Clone, Debug)]
    pub(crate) struct Request {
        /// `METHOD path`, the query included.
        pub line: String,
        pub authorization: Option<String>,
    }

    #[derive(Default)]
    struct State {
        /// `(repo, tag or digest)` → `(content type, bytes)`.
        manifests: BTreeMap<(String, String), (String, Vec<u8>)>,
        /// `(repo, tag)` a `PUT` is refused on, as an immutable tag is.
        immutable: BTreeSet<(String, String)>,
        /// The statuses the next `PUT`s (blob or manifest) are turned away
        /// with, in order, before any is written.
        turned_away: VecDeque<&'static str>,
        /// `(repo, digest)` of every blob uploaded.
        blobs: BTreeSet<(String, String)>,
        /// Uploads opened, for each one's `Location`.
        uploads: u64,
        requests: Vec<Request>,
        /// The `scope` of every `/token` request, decoded.
        scopes: Vec<String>,
    }

    pub(crate) struct MockRegistry {
        port: u16,
        state: Arc<Mutex<State>>,
    }

    /// A one-config, no-layer OCI image manifest, with its `mediaType`.
    pub(crate) fn oci_manifest() -> Vec<u8> {
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": oci_client::manifest::OCI_IMAGE_MEDIA_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
                "size": 2,
            },
            "layers": [],
        })
        .to_string()
        .into_bytes()
    }

    pub(crate) fn digest_of(bytes: &[u8]) -> String {
        format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
    }

    fn content_type_of(bytes: &[u8]) -> String {
        super::manifest_media_type(bytes).expect("a manifest the test wrote")
    }

    impl MockRegistry {
        /// `basic`: the `Authorization` every request must carry, or `None`
        /// for an open registry.
        pub(crate) fn start(basic: Option<&'static str>) -> Self {
            Self::start_with(basic.map_or(Auth::Open, Auth::Basic))
        }

        /// A registry behind the token flow (see [`Auth::Bearer`]): `/token`
        /// grants a token only to a request carrying `basic`.
        pub(crate) fn start_bearer(basic: &'static str) -> Self {
            Self::start_with(Auth::Bearer(basic))
        }

        fn start_with(auth: Auth) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let state = Arc::new(Mutex::new(State::default()));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(conn) = conn else { return };
                    let state = Arc::clone(&shared);
                    std::thread::spawn(move || serve(conn, auth, port, &state));
                }
            });
            MockRegistry { port, state }
        }

        /// Refuse every `PUT` on `tag` in `repo`, as a registry refuses to move
        /// an immutable tag.
        pub(crate) fn make_immutable(&self, repo: &str, tag: &str) {
            self.state
                .lock()
                .expect("lock")
                .immutable
                .insert((repo.to_string(), tag.to_string()));
        }

        /// Turn the next `PUT`s (blob or manifest) away, one per status, in
        /// order (e.g. `"429 Too Many Requests"`), with the body ECR sends a
        /// throttled `PutImage`; the `PUT`s after them are served.
        pub(crate) fn turn_away_puts(&self, statuses: &[&'static str]) {
            self.state
                .lock()
                .expect("lock")
                .turned_away
                .extend(statuses);
        }

        pub(crate) fn host(&self) -> String {
            format!("127.0.0.1:{}", self.port)
        }

        /// Store `bytes` under `tag` (and its digest) in `repo`; returns the digest.
        pub(crate) fn put(&self, repo: &str, tag: &str, bytes: &[u8]) -> String {
            let digest = digest_of(bytes);
            let entry = (content_type_of(bytes), bytes.to_vec());
            let mut s = self.state.lock().expect("lock");
            s.manifests
                .insert((repo.to_string(), tag.to_string()), entry.clone());
            s.manifests
                .insert((repo.to_string(), digest.clone()), entry);
            digest
        }

        /// The `(content type, bytes)` stored under `reference` in `repo`.
        pub(crate) fn get(&self, repo: &str, reference: &str) -> Option<(String, Vec<u8>)> {
            self.state
                .lock()
                .expect("lock")
                .manifests
                .get(&(repo.to_string(), reference.to_string()))
                .cloned()
        }

        /// Every request received, in order.
        pub(crate) fn log(&self) -> Vec<Request> {
            self.state.lock().expect("lock").requests.clone()
        }

        /// `METHOD path` of every request received, in order.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.log().into_iter().map(|r| r.line).collect()
        }

        /// Every `Authorization` header received.
        pub(crate) fn authorizations(&self) -> Vec<String> {
            self.log()
                .into_iter()
                .filter_map(|r| r.authorization)
                .collect()
        }

        /// The `scope` of every `/token` request, in order.
        pub(crate) fn scopes(&self) -> Vec<String> {
            self.state.lock().expect("lock").scopes.clone()
        }
    }

    fn envelope(code: &str) -> Vec<u8> {
        serde_json::json!({"errors": [{"code": code, "message": code}]})
            .to_string()
            .into_bytes()
    }

    /// `application/x-www-form-urlencoded` decoding, enough for a scope.
    fn form_decode(s: &str) -> String {
        let mut out = Vec::with_capacity(s.len());
        let mut bytes = s.bytes();
        while let Some(b) = bytes.next() {
            match b {
                b'+' => out.push(b' '),
                b'%' => {
                    let hex: Vec<u8> = bytes.by_ref().take(2).collect();
                    let hex = std::str::from_utf8(&hex).expect("ascii escape");
                    out.push(u8::from_str_radix(hex, 16).expect("hex escape"));
                }
                b => out.push(b),
            }
        }
        String::from_utf8(out).expect("utf-8 query")
    }

    /// The value of `key` in `query`, decoded.
    fn query_param(query: &str, key: &str) -> Option<String> {
        query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| form_decode(v))
    }

    fn serve(conn: std::net::TcpStream, auth_mode: Auth, port: u16, state: &Mutex<State>) {
        let mut out = conn.try_clone().expect("clone stream");
        let mut rd = std::io::BufReader::new(conn);
        loop {
            let mut line = String::new();
            if rd.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let (mut len, mut auth, mut ctype) = (0usize, None, String::new());
            loop {
                let mut h = String::new();
                if rd.read_line(&mut h).unwrap_or(0) == 0 {
                    return;
                }
                let h = h.trim_end();
                if h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    let v = v.trim().to_string();
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.parse().expect("content-length");
                    } else if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v);
                    } else if k.eq_ignore_ascii_case("content-type") {
                        ctype = v;
                    }
                }
            }
            let mut body = vec![0u8; len];
            rd.read_exact(&mut body).expect("body");

            let mut s = state.lock().expect("lock");
            s.requests.push(Request {
                line: format!("{method} {path}"),
                authorization: auth.clone(),
            });
            let mut headers = Vec::new();
            let is_manifest = path.starts_with("/v2/") && path.contains("/manifests/");
            let has_token = auth
                .as_deref()
                .and_then(|a| a.strip_prefix("Bearer "))
                .is_some_and(|t| t == BEARER_TOKEN);
            let (status, resp): (&str, Vec<u8>) = if let Auth::Basic(basic) = auth_mode
                && auth.as_deref() != Some(basic)
            {
                headers.push("WWW-Authenticate: Basic realm=\"mock\"".to_string());
                ("401 Unauthorized", envelope("UNAUTHORIZED"))
            } else if let Auth::Bearer(basic) = auth_mode
                && let Some(query) = path.strip_prefix("/token?")
            {
                if let Some(scope) = query_param(query, "scope") {
                    s.scopes.push(scope);
                }
                if auth.as_deref() == Some(basic) {
                    let token = serde_json::json!({ "token": BEARER_TOKEN });
                    ("200 OK", token.to_string().into_bytes())
                } else {
                    ("401 Unauthorized", envelope("UNAUTHORIZED"))
                }
            } else if let Auth::Bearer(_) = auth_mode
                && !has_token
            {
                if is_manifest && (method == "HEAD" || method == "GET") {
                    ("404 Not Found", envelope("NAME_UNKNOWN"))
                } else {
                    headers.push(format!(
                        "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"mock\""
                    ));
                    ("401 Unauthorized", envelope("UNAUTHORIZED"))
                }
            } else if path == "/v2/" {
                ("200 OK", b"{}".to_vec())
            } else if method == "PUT"
                && let Some(status) = s.turned_away.pop_front()
            {
                (
                    status,
                    br#"{"errors":[{"code":"TOOMANYREQUESTS","message":"Rate exceeded"}]}"#
                        .to_vec(),
                )
            } else if let Some((repo, rest)) = path
                .strip_prefix("/v2/")
                .and_then(|p| p.split_once("/blobs/"))
            {
                // Monolithic uploads only: POST opens one, PUT `?digest=`
                // closes it with the whole body.
                let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
                match method.as_str() {
                    "POST" if rest == "uploads/" => {
                        s.uploads += 1;
                        headers.push(format!("Location: /v2/{repo}/blobs/uploads/{}", s.uploads));
                        ("202 Accepted", Vec::new())
                    }
                    "PUT" if rest.starts_with("uploads/") => {
                        let digest = query_param(query, "digest").expect("digest");
                        assert_eq!(digest_of(&body), digest, "the body is the blob it names");
                        s.blobs.insert((repo.to_string(), digest.clone()));
                        headers.push(format!("Location: /v2/{repo}/blobs/{digest}"));
                        ("201 Created", Vec::new())
                    }
                    "HEAD" if s.blobs.contains(&(repo.to_string(), rest.to_string())) => {
                        ("200 OK", Vec::new())
                    }
                    _ => ("404 Not Found", envelope("BLOB_UNKNOWN")),
                }
            } else if let Some((repo, reference)) = path
                .strip_prefix("/v2/")
                .and_then(|p| p.split_once("/manifests/"))
            {
                let key = (repo.to_string(), reference.to_string());
                match method.as_str() {
                    "PUT" if s.immutable.contains(&key) => {
                        ("400 Bad Request", envelope("TAG_INVALID"))
                    }
                    "PUT" => {
                        let digest = digest_of(&body);
                        let entry = (ctype.clone(), body.clone());
                        s.manifests.insert(key, entry.clone());
                        s.manifests
                            .insert((repo.to_string(), digest.clone()), entry);
                        headers.push(format!("Location: /v2/{repo}/manifests/{digest}"));
                        headers.push(format!("Docker-Content-Digest: {digest}"));
                        ("201 Created", Vec::new())
                    }
                    _ => match s.manifests.get(&key) {
                        Some((ctype, bytes)) => {
                            headers.push(format!("Content-Type: {ctype}"));
                            headers.push(format!("Docker-Content-Digest: {}", digest_of(bytes)));
                            ("200 OK", bytes.clone())
                        }
                        None if s.manifests.keys().any(|(r, _)| r == repo) => {
                            ("404 Not Found", envelope("MANIFEST_UNKNOWN"))
                        }
                        None => ("404 Not Found", envelope("NAME_UNKNOWN")),
                    },
                }
            } else {
                ("404 Not Found", envelope("NOT_FOUND"))
            };
            drop(s);
            let headers: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
            let head = format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\n\r\n",
                resp.len()
            );
            // A HEAD answer carries the length of the body it does not send.
            let sent = out.write_all(head.as_bytes()).and_then(|()| {
                if method == "HEAD" {
                    Ok(())
                } else {
                    out.write_all(&resp)
                }
            });
            if sent.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The warning offers a ref that the user can paste into `src` as it is. It
    /// names the digest the tag pointed at.
    #[test]
    fn a_resolved_ref_pins_the_digest_and_keeps_the_spelling() {
        let d = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let pin = |r: &str| pinned_ref(&r.parse::<Reference>().expect("ref"), d);

        // A private registry keeps the spelling the BUILD file used.
        assert_eq!(
            pin("cgr.dev/chainguard/static:latest-glibc"),
            format!("cgr.dev/chainguard/static@{d}")
        );
        // Docker Hub shorthand expands, because `alpine` alone is not a ref any
        // other tool would resolve the same way.
        assert_eq!(
            pin("alpine:3.20"),
            format!("docker.io/library/alpine@{d}"),
            "shorthand expands: `alpine@sha256:…` is not a ref every tool agrees on"
        );
        // Already pinned: the digest appears once, not twice.
        assert_eq!(
            pin(&format!("cgr.dev/chainguard/static@{d}")),
            format!("cgr.dev/chainguard/static@{d}")
        );
        // The result parses as a ref again, so it can be used as `src`.
        assert!(
            pin("cgr.dev/chainguard/static:latest-glibc")
                .parse::<Reference>()
                .is_ok()
        );
    }

    /// `oci_push` writes the reference it pushed to as its output, always with
    /// the tag the registry stored it under.
    #[test]
    fn full_ref_always_names_registry_repository_and_tag() {
        let d = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for (given, full) in [
            ("reg.io/me/app:1.2", "reg.io/me/app:1.2".to_string()),
            // No tag: the push went to `latest`, so the output says so.
            ("reg.io/me/app", "reg.io/me/app:latest".to_string()),
            // A port is not a tag.
            (
                "localhost:5000/app",
                "localhost:5000/app:latest".to_string(),
            ),
            ("localhost:5000/app:v1", "localhost:5000/app:v1".to_string()),
            // Docker Hub shorthand expands to what was actually addressed.
            ("alpine", "docker.io/library/alpine:latest".to_string()),
            ("me/app:dev", "docker.io/me/app:dev".to_string()),
            // A digest is kept, with the tag beside it when there is one.
            (
                &format!("reg.io/me/app:1.2@{d}") as &str,
                format!("reg.io/me/app:1.2@{d}"),
            ),
        ] {
            assert_eq!(full_ref(given).expect("parse"), full, "{given}");
        }
        assert!(full_ref("").is_err());
        assert!(full_ref("Reg.io/UPPER/app").is_err());
    }

    /// One request the mock registry received.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        target: String,
        body: Vec<u8>,
    }

    /// A registry that answers blob uploads the way Google Artifact Registry
    /// does: the `Location` a PATCH returns is a `/v2/…/pkg/…` URL that refuses
    /// any further PATCH with 405, though it takes the closing PUT.
    ///
    /// Plain HTTP/1.1 over a std listener, one thread per connection, keep-alive.
    /// Every request is recorded so a test can say what reached the wire.
    fn artifact_registry_mock() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        use std::io::{BufRead as _, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut out = conn.try_clone().expect("clone stream");
                    let mut rd = std::io::BufReader::new(conn);
                    loop {
                        let mut line = String::new();
                        if rd.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut len = 0usize;
                        loop {
                            let mut h = String::new();
                            if rd.read_line(&mut h).unwrap_or(0) == 0 {
                                return;
                            }
                            let h = h.trim_end();
                            if h.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                len = v.trim().parse().expect("content-length");
                            }
                        }
                        let mut body = vec![0u8; len];
                        rd.read_exact(&mut body).expect("body");

                        let path = target.split('?').next().unwrap_or_default();
                        let (status, location) = match method.as_str() {
                            "GET" if path == "/v2/" => ("200 OK", None),
                            "POST" if path.ends_with("/blobs/uploads/") => (
                                "202 Accepted",
                                Some("/artifacts-uploads/namespaces/p/repositories/r/uploads/ID1"),
                            ),
                            "PATCH" if path.starts_with("/artifacts-uploads/") => {
                                ("202 Accepted", Some("/v2/p/r/pkg/blobs/uploads/ID2"))
                            }
                            "PATCH" => ("405 Method Not Allowed", None),
                            "PUT" if target.contains("?digest=") => {
                                ("201 Created", Some("/v2/p/r/img/blobs/sha256:stored"))
                            }
                            _ => ("404 Not Found", None),
                        };
                        log.lock().expect("log").push(Seen {
                            method,
                            target,
                            body,
                        });
                        let location = location
                            .map(|l| format!("Location: {l}\r\n"))
                            .unwrap_or_default();
                        let resp =
                            format!("HTTP/1.1 {status}\r\n{location}Content-Length: 0\r\n\r\n");
                        if out.write_all(resp.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, seen)
    }

    /// A blob larger than one upload chunk reaches a registry whose post-PATCH
    /// `Location` refuses another PATCH, as Google Artifact Registry does.
    ///
    /// A chunked upload (POST, a PATCH per 512 KiB, PUT) gets a 405 from that
    /// `Location` on the second PATCH, so every layer over one chunk fails to
    /// push. One request with the whole body needs no PATCH.
    #[tokio::test]
    async fn a_blob_larger_than_a_chunk_pushes_in_one_request() {
        use sha2::Digest as _;

        let (port, seen) = artifact_registry_mock();
        let client = client(true);
        let reference: Reference = format!("127.0.0.1:{port}/p/r/img:t").parse().expect("ref");

        // More than two 512 KiB chunks, and not a multiple of one.
        let len: usize = 1024 * 1024 + 7;
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&data)));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("blob");
        std::fs::write(&path, &data).expect("write");
        // The same bytes inside a larger file, as an `oci-archive` holds them.
        let archive = dir.path().join("archive");
        let mut padded = vec![0xAAu8; 4099];
        padded.extend_from_slice(&data);
        padded.extend_from_slice(&[0xBB; 13]);
        std::fs::write(&archive, &padded).expect("write archive");

        for blob in [
            Blob::File(path),
            Blob::FileRange {
                path: archive,
                offset: 4099,
                len: len as u64,
            },
            Blob::Bytes(data.clone()),
        ] {
            seen.lock().expect("log").clear();
            push_blob(
                &client,
                &reference,
                &blob,
                &digest,
                &FAST_RETRY,
                &hcore::hasync::StdCancellationToken::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("push {blob:?}: {e:#}"));

            let seen = seen.lock().expect("log").clone();
            let carrying: Vec<_> = seen.iter().filter(|s| !s.body.is_empty()).collect();
            assert_eq!(
                carrying.len(),
                1,
                "the whole blob goes in exactly one request, got: {:?}",
                seen.iter()
                    .map(|s| format!("{} {} ({} bytes)", s.method, s.target, s.body.len()))
                    .collect::<Vec<_>>()
            );
            let only = carrying.first().expect("one request");
            assert_eq!(only.method, "PUT", "the body rides the closing PUT");
            assert!(
                only.target
                    .contains(&format!("digest={}", digest.replace(':', "%3A"))),
                "the PUT names the digest: {}",
                only.target
            );
            assert!(only.body == data, "the registry stores exactly the blob");
        }
    }

    /// An empty blob can be pushed. The client's monolithic upload refuses an
    /// empty body (`PushNoDataError`), so the push is a POST and the closing PUT.
    #[tokio::test]
    async fn an_empty_blob_pushes() {
        use sha2::Digest as _;

        let (port, seen) = artifact_registry_mock();
        let client = client(true);
        let reference: Reference = format!("127.0.0.1:{port}/p/r/img:t").parse().expect("ref");
        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(b"")));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("empty");
        std::fs::write(&path, b"").expect("write");

        for blob in [Blob::File(path), Blob::Bytes(Vec::new())] {
            seen.lock().expect("log").clear();
            push_blob(
                &client,
                &reference,
                &blob,
                &digest,
                &FAST_RETRY,
                &hcore::hasync::StdCancellationToken::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("push {blob:?}: {e:#}"));
            let methods: Vec<_> = seen
                .lock()
                .expect("log")
                .iter()
                .map(|s| s.method.clone())
                .collect();
            assert_eq!(methods, ["POST", "PUT"], "no PATCH for an empty blob");
        }
    }

    /// An image is missing only when the registry says "unknown". An identity
    /// problem or an outage is an error, so an expired credential never reports
    /// a published image as absent.
    #[test]
    fn only_an_unknown_answer_counts_as_not_found() {
        use oci_client::errors::{OciDistributionError as E, OciEnvelope, OciError, OciErrorCode};
        let env = |codes: Vec<OciErrorCode>| E::RegistryError {
            envelope: OciEnvelope {
                errors: codes
                    .into_iter()
                    .map(|code| OciError {
                        code,
                        message: String::new(),
                        detail: serde_json::Value::Null,
                    })
                    .collect(),
            },
            url: "u".into(),
        };
        let server = |code| E::ServerError {
            code,
            url: "u".into(),
            message: String::new(),
        };
        for (e, missing) in [
            (server(404), true),
            (env(vec![OciErrorCode::ManifestUnknown]), true),
            (env(vec![OciErrorCode::NameUnknown]), true),
            (env(vec![OciErrorCode::NotFound]), true),
            (server(401), false),
            (server(403), false),
            (server(500), false),
            (E::UnauthorizedError { url: "u".into() }, false),
            (E::AuthenticationFailure("no".into()), false),
            (env(vec![OciErrorCode::Denied]), false),
            (env(vec![OciErrorCode::Unauthorized]), false),
            (env(vec![OciErrorCode::Toomanyrequests]), false),
            // One unknown beside a denial is still a denial.
            (
                env(vec![OciErrorCode::ManifestUnknown, OciErrorCode::Denied]),
                false,
            ),
            (env(vec![]), false),
            (
                env(vec![OciErrorCode::Other("MANIFEST_UNKNOWN_ISH".into())]),
                false,
            ),
        ] {
            assert_eq!(is_not_found(&e), missing, "{e}");
        }
    }

    /// A refusal is a typed 401 or 403 anywhere in the chain: a status,
    /// `UNAUTHORIZED` or `DENIED`, or a refused token exchange. A missing image,
    /// an outage or a bare message is not one, whatever its text says.
    #[test]
    fn only_a_typed_401_or_403_is_a_refusal() {
        use oci_client::errors::{OciDistributionError as E, OciEnvelope, OciError, OciErrorCode};
        let env = |code: OciErrorCode| E::RegistryError {
            envelope: OciEnvelope {
                errors: vec![OciError {
                    code,
                    message: String::new(),
                    detail: serde_json::Value::Null,
                }],
            },
            url: "u".into(),
        };
        let server = |code| E::ServerError {
            code,
            url: "u".into(),
            message: String::new(),
        };
        for (e, refused) in [
            (E::UnauthorizedError { url: "u".into() }, true),
            (E::AuthenticationFailure("no".into()), true),
            (server(401), true),
            (server(403), true),
            (env(OciErrorCode::Unauthorized), true),
            (env(OciErrorCode::Denied), true),
            (server(404), false),
            (server(500), false),
            (env(OciErrorCode::ManifestUnknown), false),
            (E::GenericError(Some("401 Unauthorized".into())), false),
        ] {
            let shown = e.to_string();
            let err = anyhow::Error::new(e).context("look up x");
            assert_eq!(is_refused(&err), refused, "{shown}");
        }
        assert!(!is_refused(&anyhow::anyhow!("HTTP 401 Unauthorized")));
    }

    #[test]
    fn a_manifest_is_pushed_back_as_its_own_media_type() {
        use oci_client::manifest::{
            IMAGE_MANIFEST_LIST_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE,
        };
        for (raw, want) in [
            (
                format!(r#"{{"mediaType":"{IMAGE_MANIFEST_LIST_MEDIA_TYPE}","manifests":[]}}"#),
                IMAGE_MANIFEST_LIST_MEDIA_TYPE,
            ),
            // No `mediaType`: an index is told apart by its `manifests`.
            (
                r#"{"schemaVersion":2,"manifests":[]}"#.to_string(),
                OCI_IMAGE_INDEX_MEDIA_TYPE,
            ),
            (
                r#"{"schemaVersion":2,"config":{},"layers":[]}"#.to_string(),
                OCI_IMAGE_MEDIA_TYPE,
            ),
        ] {
            assert_eq!(
                manifest_media_type(raw.as_bytes()).expect(&raw),
                want,
                "{raw}"
            );
        }
        assert!(manifest_media_type(b"not json").is_err());
        assert!(manifest_media_type(br#"{"mediaType":1}"#).is_err());
    }

    /// Three attempts, a millisecond or two apart.
    const FAST_RETRY: Retry = Retry {
        attempts: 3,
        first: std::time::Duration::from_millis(1),
        max: std::time::Duration::from_millis(2),
    };

    /// A one-image layout in `dir`: [`testreg::oci_manifest`] and its `{}`
    /// config. Returns it with the manifest's digest.
    fn one_image_layout(dir: &std::path::Path) -> (Layout, String) {
        let manifest = testreg::oci_manifest();
        let digest = testreg::digest_of(&manifest);
        let index = archive::oci_index(vec![archive::image_manifest_entry(
            digest.clone(),
            manifest.len() as i64,
            None,
        )]);
        let blobs = archive::Blobs::from([
            (digest.clone(), Blob::Bytes(manifest)),
            (testreg::digest_of(b"{}"), Blob::Bytes(b"{}".to_vec())),
        ]);
        let path = dir.join("img");
        archive::write_layout_dir_blobs(&path, &index, &blobs).expect("write layout");
        (Layout::read(&path).expect("read layout"), digest)
    }

    async fn push_to(
        reg: &testreg::MockRegistry,
        layout: &Layout,
        tag: &str,
    ) -> anyhow::Result<String> {
        push_layout(
            layout,
            &format!("{}/acme/app:{tag}", reg.host()),
            true,
            &RegistryCredentials::None,
            &FAST_RETRY,
            &hcore::hasync::StdCancellationToken::new(),
        )
        .await
    }

    fn count(reg: &testreg::MockRegistry, line: &str) -> usize {
        reg.requests()
            .iter()
            .filter(|r| r.starts_with(line))
            .count()
    }

    /// A push the registry turns away for now is retried: a blob upload
    /// starts over (a new POST), and a manifest write is sent again.
    #[tokio::test]
    async fn a_push_turned_away_for_now_is_retried() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (layout, digest) = one_image_layout(dir.path());
        let reg = testreg::MockRegistry::start(None);

        // The config blob's upload is turned away twice, then lands.
        reg.turn_away_puts(&["429 Too Many Requests", "503 Service Unavailable"]);
        assert_eq!(push_to(&reg, &layout, "1").await.expect("push"), digest);
        assert_eq!(count(&reg, "POST /v2/acme/app/blobs/uploads/"), 3);
        assert!(reg.get("acme/app", "1").is_some());

        // The blob is there now: the manifest write is what is turned away.
        reg.turn_away_puts(&["429 Too Many Requests", "429 Too Many Requests"]);
        assert_eq!(push_to(&reg, &layout, "2").await.expect("push"), digest);
        assert_eq!(count(&reg, "PUT /v2/acme/app/manifests/2"), 3);
        assert_eq!(
            count(&reg, "POST /v2/acme/app/blobs/uploads/"),
            3,
            "nothing re-uploaded"
        );
    }

    /// Rate-limited on every attempt: the error names the blob and leads with
    /// the rate limit, and stops at the policy's attempts.
    #[tokio::test]
    async fn a_push_rate_limited_on_every_attempt_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (layout, _) = one_image_layout(dir.path());
        let reg = testreg::MockRegistry::start(None);
        reg.turn_away_puts(&["429 Too Many Requests"; 10]);
        let err = format!(
            "{:#}",
            push_to(&reg, &layout, "1").await.expect_err("limited")
        );
        assert!(
            err.contains(&format!("push blob {}", testreg::digest_of(b"{}"))),
            "{err}"
        );
        assert!(
            err.contains("the registry rate-limited every attempt (HTTP 429)"),
            "{err}"
        );
        assert!(err.contains("(3 attempts over "), "{err}");
        assert_eq!(count(&reg, "POST /v2/acme/app/blobs/uploads/"), 3);
        assert!(reg.get("acme/app", "1").is_none());
    }

    /// A multi-platform list is retagged whole, as its own type, and a
    /// reference by digest works as well as one by tag.
    #[tokio::test]
    async fn a_list_is_retagged_whole_by_tag_or_digest() {
        use oci_client::manifest::IMAGE_MANIFEST_LIST_MEDIA_TYPE;
        let reg = testreg::MockRegistry::start(None);
        let list = format!(
            r#"{{"schemaVersion":2,"mediaType":"{IMAGE_MANIFEST_LIST_MEDIA_TYPE}","manifests":[]}}"#
        )
        .into_bytes();
        let digest = reg.put("acme/app", "build-1", &list);
        for (source, tag) in [
            (format!("{}/acme/app:build-1", reg.host()), "by-tag"),
            (format!("{}/acme/app@{digest}", reg.host()), "by-digest"),
        ] {
            let pinned = super::tag(
                &source,
                &[tag.to_string()],
                true,
                &RegistryCredentials::None,
                &super::super::retry::REGISTRY,
                &hcore::hasync::StdCancellationToken::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("{source}: {e:#}"));
            assert_eq!(pinned, format!("{}/acme/app@{digest}", reg.host()));
            let (ctype, bytes) = reg.get("acme/app", tag).expect(tag);
            assert_eq!(ctype, IMAGE_MANIFEST_LIST_MEDIA_TYPE);
            assert_eq!(bytes, list);
        }
    }

    /// A lookup is a `HEAD`: nothing is downloaded when the registry sends the
    /// digest header.
    #[tokio::test]
    async fn a_lookup_downloads_no_manifest() {
        let reg = testreg::MockRegistry::start(None);
        let digest = reg.put("acme/app", "1", &testreg::oci_manifest());
        let source = format!("{}/acme/app:1", reg.host());
        let found = manifest_ref(&source, true, &RegistryCredentials::None)
            .await
            .expect("lookup");
        assert_eq!(
            found,
            Lookup::Found(format!("{}/acme/app@{digest}", reg.host()))
        );
        assert!(
            !reg.requests().iter().any(|r| r.starts_with("GET /v2/acme")),
            "{:?}",
            reg.requests()
        );
    }

    /// How long a held blob response waits for the others before it is sent
    /// anyway: a pull that never has enough downloads in flight then fails its
    /// assertion instead of hanging.
    const HOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    #[derive(Default)]
    struct BlobTraffic {
        arrived: usize,
        in_flight: usize,
        peak: usize,
        digests: Vec<String>,
    }

    /// A registry serving fixed manifests and blobs, which answers no blob
    /// until `hold` of them have been asked for. So a test knows that downloads
    /// overlap.
    struct BlobRegistry {
        port: u16,
        traffic: std::sync::Arc<(std::sync::Mutex<BlobTraffic>, std::sync::Condvar)>,
    }

    impl BlobRegistry {
        /// `manifests` by tag or digest; `blobs` by the digest they are asked
        /// for under, which a test may make wrong on purpose.
        fn start(
            hold: usize,
            manifests: std::collections::BTreeMap<String, Vec<u8>>,
            blobs: std::collections::BTreeMap<String, Vec<u8>>,
        ) -> Self {
            use std::io::{BufRead as _, Write as _};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let traffic = std::sync::Arc::new((
                std::sync::Mutex::new(BlobTraffic::default()),
                std::sync::Condvar::new(),
            ));
            let content = std::sync::Arc::new((manifests, blobs));
            let shared = std::sync::Arc::clone(&traffic);
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut conn) = conn else { return };
                    let traffic = std::sync::Arc::clone(&shared);
                    let content = std::sync::Arc::clone(&content);
                    std::thread::spawn(move || {
                        let mut rd = std::io::BufReader::new(conn.try_clone().expect("clone"));
                        let mut line = String::new();
                        rd.read_line(&mut line).expect("request line");
                        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        loop {
                            let mut h = String::new();
                            if rd.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                                break;
                            }
                        }
                        let (manifests, blobs) = &*content;
                        let last = path.rsplit('/').next().unwrap_or("");
                        let is_blob = path.contains("/blobs/");
                        let (status, ctype, body) = if is_blob {
                            let (lock, cond) = &*traffic;
                            let mut t = lock.lock().expect("lock");
                            t.arrived += 1;
                            t.in_flight += 1;
                            t.peak = t.peak.max(t.in_flight);
                            t.digests.push(last.to_string());
                            cond.notify_all();
                            let (t, _) = cond
                                .wait_timeout_while(t, HOLD_TIMEOUT, |t| t.arrived < hold)
                                .expect("wait");
                            drop(t);
                            let body = blobs.get(last).cloned().unwrap_or_default();
                            ("200 OK", "application/octet-stream".to_string(), body)
                        } else if path.contains("/manifests/") {
                            let body = manifests.get(last).cloned().expect("known manifest");
                            let ctype = manifest_media_type(&body).expect("media type");
                            ("200 OK", ctype, body)
                        } else {
                            ("200 OK", "application/json".to_string(), b"{}".to_vec())
                        };
                        if is_blob {
                            // Before the body goes out: the client may ask for
                            // the next blob the moment it has this one.
                            traffic.0.lock().expect("lock").in_flight -= 1;
                        }
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n",
                            body.len()
                        );
                        // A client that gave up on the pull has hung up.
                        drop(conn.write_all(head.as_bytes()));
                        drop(conn.write_all(&body));
                    });
                }
            });
            Self { port, traffic }
        }

        async fn pull(&self, blob_dir: &std::path::Path) -> anyhow::Result<Pulled> {
            pull_layout(
                &format!("127.0.0.1:{}/acme/app:1", self.port),
                &super::super::pull::PlatformSelect::All,
                true,
                blob_dir,
                &RegistryCredentials::None,
            )
            .await
        }

        fn traffic(&self) -> std::sync::MutexGuard<'_, BlobTraffic> {
            self.traffic.0.lock().expect("lock")
        }
    }

    fn image_manifest(config: &[u8], layers: &[Vec<u8>]) -> Vec<u8> {
        let layers: Vec<_> = layers
            .iter()
            .map(|l| {
                serde_json::json!({
                    "mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "digest": testreg::digest_of(l),
                    "size": l.len(),
                })
            })
            .collect();
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": oci_client::manifest::OCI_IMAGE_MEDIA_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": testreg::digest_of(config),
                "size": config.len(),
            },
            "layers": layers,
        })
        .to_string()
        .into_bytes()
    }

    fn by_digest(blobs: &[Vec<u8>]) -> std::collections::BTreeMap<String, Vec<u8>> {
        blobs
            .iter()
            .map(|b| (testreg::digest_of(b), b.clone()))
            .collect()
    }

    fn file_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
            .collect();
        names.sort();
        names
    }

    /// Every pull writes into one shared store, so two images with a layer in
    /// common download it at the same time. Neither may touch the other's
    /// half-written file.
    #[tokio::test]
    async fn two_pulls_of_one_blob_into_one_store_do_not_collide() {
        let config = b"{\"shared\":true}".to_vec();
        let reg = BlobRegistry::start(
            2,
            [("1".to_string(), image_manifest(&config, &[]))].into(),
            by_digest(std::slice::from_ref(&config)),
        );
        let store = tempfile::tempdir().expect("tempdir");
        let (a, b) = tokio::join!(reg.pull(store.path()), reg.pull(store.path()));
        a.expect("first pull");
        b.expect("second pull");
        assert_eq!(reg.traffic().peak, 2, "the two downloads overlapped");
        let name = testreg::digest_of(&config).replace(':', "_");
        assert_eq!(
            file_names(store.path()),
            std::slice::from_ref(&name),
            "one blob, and no leftover temp file"
        );
        assert_eq!(
            std::fs::read(store.path().join(name)).expect("read"),
            config
        );
    }

    /// Blobs are fetched [`BLOB_DOWNLOADS`] at a time: no fewer, no more.
    #[tokio::test]
    async fn layers_download_in_parallel_up_to_the_bound() {
        let config = b"{}".to_vec();
        let layers: Vec<Vec<u8>> = (0..8u8).map(|i| vec![i; 1000 + usize::from(i)]).collect();
        let mut all = layers.clone();
        all.push(config.clone());
        // Held for one more than the bound. Only a pull that breaks the bound
        // reaches that count, and the timeout releases a pull that does not.
        let reg = BlobRegistry::start(
            BLOB_DOWNLOADS + 1,
            [("1".to_string(), image_manifest(&config, &layers))].into(),
            by_digest(&all),
        );
        let store = tempfile::tempdir().expect("tempdir");
        let pulled = reg.pull(store.path()).await.expect("pull");
        assert_eq!(reg.traffic().peak, BLOB_DOWNLOADS);
        for blob in &all {
            let digest = testreg::digest_of(blob);
            let Some(Blob::File(path)) = pulled.blobs.get(&digest) else {
                panic!("{digest} was not pulled to a file");
            };
            assert_eq!(&std::fs::read(path).expect("read"), blob);
        }
    }

    /// Ctrl-C with downloads in flight ends the pull, and drops the downloads and
    /// their temp files.
    #[tokio::test]
    async fn a_cancelled_pull_leaves_no_temp_file() {
        let config = b"{}".to_vec();
        let layers = [b"one".to_vec(), b"two".to_vec()];
        let reg = BlobRegistry::start(
            usize::MAX,
            [("1".to_string(), image_manifest(&config, &layers))].into(),
            by_digest(&layers),
        );
        let store = tempfile::tempdir().expect("tempdir");
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let cancel_once_asked = async {
            while reg.traffic().arrived < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            assert_eq!(file_names(store.path()).len(), 3, "each has a temp file");
            ctoken.cancel();
        };
        let (pulled, ()) = tokio::join!(
            until_cancelled(reg.pull(store.path()), &ctoken),
            cancel_once_asked
        );
        let err = pulled.err().expect("no blob was answered");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(file_names(store.path()), Vec::<String>::new());
    }

    /// The next pull removes what a killed pull left. The temp file of a live
    /// pull stays, and so does a finished blob of any age.
    #[test]
    fn only_stale_partials_are_swept() {
        let store = tempfile::tempdir().expect("tempdir");
        let old = std::time::SystemTime::now() - PARTIAL_SWEEP_AGE * 2;
        for (name, stale) in [
            ("pull-dead.partial", true),
            ("pull-live.partial", false),
            ("sha256_done", true),
        ] {
            let file = std::fs::File::create(store.path().join(name)).expect("create");
            if stale {
                file.set_modified(old).expect("age");
            }
        }
        sweep_partials(store.path());
        assert_eq!(
            file_names(store.path()),
            ["pull-live.partial", "sha256_done"]
        );
    }

    /// The next pull, of another image, downloads only what the store lacks.
    #[tokio::test]
    async fn a_stored_layer_is_not_downloaded_again() {
        let config = b"{}".to_vec();
        let (base, app) = (b"base".to_vec(), b"app".to_vec());
        let store = tempfile::tempdir().expect("tempdir");
        let serve = |layers: &[Vec<u8>]| {
            let mut blobs = by_digest(layers);
            blobs.extend(by_digest(std::slice::from_ref(&config)));
            BlobRegistry::start(
                0,
                [("1".to_string(), image_manifest(&config, layers))].into(),
                blobs,
            )
        };
        let first = serve(std::slice::from_ref(&base));
        first.pull(store.path()).await.expect("first pull");

        let second = serve(&[base.clone(), app.clone()]);
        let pulled = second.pull(store.path()).await.expect("second pull");
        assert_eq!(second.traffic().digests, [testreg::digest_of(&app)]);
        for content in [&config, &base, &app] {
            let Some(Blob::File(path)) = pulled.blobs.get(&testreg::digest_of(content)) else {
                panic!("the pull lacks a blob");
            };
            assert_eq!(&std::fs::read(path).expect("blob"), content);
        }
    }

    /// A store entry that is not what its name says is replaced, not used:
    /// truncated, or of the right length with other bytes.
    #[tokio::test]
    async fn a_damaged_stored_layer_is_downloaded_again() {
        let config = b"{}".to_vec();
        let layer = b"layer".to_vec();
        for damaged in [&b"lay"[..], b"LAYER", b""] {
            let mut blobs = by_digest(std::slice::from_ref(&layer));
            blobs.extend(by_digest(std::slice::from_ref(&config)));
            let reg = BlobRegistry::start(
                0,
                [(
                    "1".to_string(),
                    image_manifest(&config, std::slice::from_ref(&layer)),
                )]
                .into(),
                blobs,
            );
            let store = tempfile::tempdir().expect("tempdir");
            let entry = store
                .path()
                .join(testreg::digest_of(&layer).replace(':', "_"));
            std::fs::write(&entry, damaged).expect("plant");
            reg.pull(store.path()).await.expect("pull");
            assert_eq!(std::fs::read(&entry).expect("entry"), layer);
        }
    }

    /// A digest is only looked up when it cannot name a file outside the store.
    #[tokio::test]
    async fn a_malformed_digest_is_never_looked_up() {
        let store = tempfile::tempdir().expect("tempdir");
        let good = testreg::digest_of(b"x");
        let file = store.path().join("file");
        std::fs::write(&file, b"x").expect("write");
        assert!(holds_blob(&file, &good).await);
        let hex = good.strip_prefix("sha256:").expect("sha256");
        for bad in [
            hex.to_string(),
            format!("sha512:{hex}"),
            format!("sha256:{}", hex.to_uppercase()),
            format!("sha256:../{hex}"),
            "sha256:".to_string(),
        ] {
            assert!(!holds_blob(&file, &bad).await, "{bad}");
        }
    }

    /// A layer two platforms share is downloaded once.
    #[tokio::test]
    async fn a_layer_shared_by_two_platforms_is_downloaded_once() {
        let base = b"base layer".to_vec();
        let (amd, arm) = (b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec());
        let images = [
            ("amd64", image_manifest(&amd, std::slice::from_ref(&base))),
            ("arm64", image_manifest(&arm, std::slice::from_ref(&base))),
        ];
        let entries: Vec<_> = images
            .iter()
            .map(|(arch, m)| {
                serde_json::json!({
                    "mediaType": oci_client::manifest::OCI_IMAGE_MEDIA_TYPE,
                    "digest": testreg::digest_of(m),
                    "size": m.len(),
                    "platform": {"os": "linux", "architecture": arch},
                })
            })
            .collect();
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": oci_client::manifest::OCI_IMAGE_INDEX_MEDIA_TYPE,
            "manifests": entries,
        })
        .to_string()
        .into_bytes();
        let mut manifests: std::collections::BTreeMap<_, _> = images
            .iter()
            .map(|(_, m)| (testreg::digest_of(m), m.clone()))
            .collect();
        manifests.insert("1".to_string(), index);
        let reg = BlobRegistry::start(1, manifests, by_digest(&[base.clone(), amd, arm]));
        let store = tempfile::tempdir().expect("tempdir");
        let pulled = reg.pull(store.path()).await.expect("pull");
        assert_eq!(pulled.blobs.len(), 6, "index, 2 manifests, 2 configs, base");
        let base = testreg::digest_of(&base);
        let asked = reg.traffic().digests.iter().filter(|d| **d == base).count();
        assert_eq!(asked, 1);
    }

    /// A blob whose bytes are not its digest's fails the pull, and leaves
    /// nothing in the shared store: not under its name, not half-written.
    #[tokio::test]
    async fn a_blob_that_is_not_its_digest_never_reaches_the_store() {
        let config = b"{}".to_vec();
        let digest = testreg::digest_of(&config);
        let reg = BlobRegistry::start(
            1,
            [("1".to_string(), image_manifest(&config, &[]))].into(),
            [(digest.clone(), b"tampered".to_vec())].into(),
        );
        let store = tempfile::tempdir().expect("tempdir");
        let err = reg
            .pull(store.path())
            .await
            .err()
            .expect("the digest does not match");
        assert!(format!("{err:#}").contains(&digest), "{err:#}");
        assert_eq!(file_names(store.path()), Vec::<String>::new());
    }

    #[test]
    fn a_registry_client_trusts_a_ca_that_only_a_variable_names() {
        let test = concat!(
            module_path!(),
            "::a_registry_client_trusts_a_ca_that_only_a_variable_names"
        );
        tls_testkit::check_ca_variable(test, |server| {
            let image = format!("{server}/app:latest");
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            // The server is no registry, so the lookup itself can fail.
            let found = runtime.block_on(manifest_ref(&image, false, &RegistryCredentials::None));
            eprintln!("{:?}", found.err());
        })
        .expect("trusted");
    }
}
