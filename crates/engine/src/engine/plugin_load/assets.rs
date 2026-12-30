//! Fetching a manifest plugin's manifest and start-up assets into the
//! plugin store, synchronously: loading runs before any request, on rayon
//! workers with no tokio runtime (the store's sync path, never
//! `stage_and_link`).
//!
//! - A `url:` manifest is stored keyed by its `.hephconfig` checksum, so a
//!   re-published URL never serves a stale manifest; a warm run reads it
//!   from the store with no request.
//! - An asset with a `url` (absolute, or relative against the `url:` as
//!   written) is downloaded, checksummed before decoding, and stored.
//! - An asset with a relative url in a `path:` manifest is read beside the
//!   manifest, checksummed and stored exactly like a download; never used in
//!   place.
//! - A `local` asset (`path:` manifests only) is used in place.
//!
//! A stored asset is held for the plugin's life through its [`TreeHold`].

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use hfetch::progress::DownloadUi;
use hplugin_store::{Checksum, Source, Store, Variant};

use crate::engine::plugin_host::{PluginAssets, StartupFetch, TreeHold};
use crate::engine::plugin_manifest::{
    AssetKind, Encoding, Manifest, ResolvedSource, Selected, VariantSource, path_kind_message,
};

/// The wait before each retry of a download that failed transiently before
/// any byte arrived (see [`hfetch::is_transient`]): four attempts over about
/// 7s, enough to ride out a short burst of 5xx from a release host.
pub(super) const DOWNLOAD_BACKOFF: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// A load never cancels: it runs while the engine is built, before any
/// request exists.
fn never() -> bool {
    false
}

/// A download over [`hfetch::Fetcher`], drawn on the load's progress line
/// while it runs. A transient failure before any byte was written is retried
/// after each wait in `backoff`; once bytes are in the store's temp file, a
/// failure is final (the store starts the next attempt over).
pub(super) struct ProgressSource<'a> {
    /// The url to fetch, userinfo kept.
    pub url: &'a str,
    pub label: String,
    pub downloads: &'a DownloadUi,
    pub backoff: &'a [Duration],
}

/// Counts what reaches the store's writer, so a retry is only tried while
/// nothing has.
struct Written<'a> {
    inner: &'a mut (dyn Write + Send),
    bytes: u64,
}

impl Write for Written<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Source for ProgressSource<'_> {
    fn describe(&self) -> String {
        hfetch::redact_url(self.url).into_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let dl = self.downloads.start(self.label.clone());
        let fetcher = hfetch::Fetcher::default();
        let mut waits = self.backoff.iter();
        let mut attempt = 1usize;
        loop {
            let mut written = Written {
                inner: &mut *out,
                bytes: 0,
            };
            let got = fetcher.get(self.url, &mut dl.count(&mut written), |len| {
                dl.set_total(len)
            });
            let err = match got {
                Ok(_) => return Ok(()),
                Err(err) => err,
            };
            if written.bytes > 0 || !hfetch::is_transient(&err) || cancelled() {
                return Err(err);
            }
            let Some(wait) = waits.next() else {
                return Err(err.context(format!(
                    "download {}: gave up after {attempt} attempts",
                    self.describe()
                )));
            };
            dl.retrying(attempt, *wait, &err);
            std::thread::sleep(*wait);
            dl.restart();
            attempt += 1;
        }
    }
}

/// Reads a `url:` manifest from the store, fetching it first unless it is
/// there: stored as an `identity` file keyed by the `.hephconfig` checksum.
/// The hold is dropped once the bytes are read; nothing keeps a manifest.
pub(super) fn read_url_manifest(
    store: &Store,
    downloads: &DownloadUi,
    url: &str,
    checksum: &str,
) -> anyhow::Result<Vec<u8>> {
    let variant = url_manifest_variant(url, checksum)?;
    let source = ProgressSource {
        url,
        label: manifest_label(url),
        downloads,
        backoff: DOWNLOAD_BACKOFF,
    };
    let held = store.ensure(&variant, &source, &never)?;
    let path = held
        .file(hplugin_store::FILE_TOKEN)
        .map(|f| held.path_of(f))
        .with_context(|| format!("stored manifest {} has no file", held.key()))?;
    std::fs::read(&path).with_context(|| format!("read stored manifest {}", path.display()))
}

/// What the progress line calls a `url:` manifest: its file name.
pub(super) fn manifest_label(url: &str) -> String {
    let shown = hfetch::redact_url(url);
    let file = shown.rsplit('/').next().unwrap_or(&shown);
    format!("plugin manifest {file}")
}

/// How a `url:` manifest is stored: an `identity` file keyed by its
/// `.hephconfig` checksum.
pub(super) fn url_manifest_variant(url: &str, checksum: &str) -> anyhow::Result<Variant> {
    let checksum = Checksum::parse(checksum)
        .with_context(|| format!("plugins entry {}: checksum", hfetch::redact_url(url)))?;
    Ok(Variant {
        encoding: Encoding::Identity,
        executable: false,
        checksum,
    })
}

/// How a manifest variant is stored: `None` for a `local` one (used in
/// place) and for one whose encoding this heph does not know.
pub(crate) fn stored_variant(v: &super::manifest::Variant) -> Option<Variant> {
    let VariantSource::Url {
        checksum,
        executable,
        ..
    } = &v.source
    else {
        return None;
    };
    Some(Variant {
        encoding: v.known_encoding()?,
        executable: *executable,
        checksum: Checksum::from_digest(*checksum.digest()),
    })
}

/// The engine's [`StartupFetch`]: every start-up asset into the store (or,
/// `local`, in place), then each entry checked to name a regular file.
pub(super) struct StoreFetch<'a> {
    pub store: &'a Store,
    pub downloads: &'a DownloadUi,
}

impl StartupFetch for StoreFetch<'_> {
    fn fetch(&self, m: &Manifest, selected: &[Selected<'_>]) -> anyhow::Result<PluginAssets> {
        let mut assets = BTreeMap::new();
        for s in selected {
            let hold = fetch_selected(self.store, self.downloads, m, s).with_context(|| {
                format!(
                    "plugin {:?} (manifest {}): fetching {}",
                    m.name,
                    m.src,
                    s.label()
                )
            })?;
            assets.insert(s.name.to_owned(), hold);
        }
        let tree = PluginAssets::new(assets);
        check_entries(m, &tree)?;
        Ok(tree)
    }
}

/// One selected variant into a [`TreeHold`].
fn fetch_selected(
    store: &Store,
    downloads: &DownloadUi,
    m: &Manifest,
    s: &Selected<'_>,
) -> anyhow::Result<TreeHold> {
    let source: Box<dyn Source + '_> = match &s.source {
        ResolvedSource::Local { path } => return Ok(TreeHold::Local(path.clone())),
        ResolvedSource::Url(url) => Box::new(ProgressSource {
            url: url.as_str(),
            label: format!("plugin {} {}", m.name, s.name),
            downloads,
            backoff: DOWNLOAD_BACKOFF,
        }),
        ResolvedSource::File { path } => Box::new(hplugin_store::FileSource::new(path)),
    };
    let VariantSource::Url {
        checksum,
        executable,
        ..
    } = &s.variant.source
    else {
        anyhow::bail!("internal: a local variant resolved to a fetched source");
    };
    let encoding = s
        .encoding
        .context("internal: a fetched variant with no known encoding")?;
    let variant = Variant {
        encoding,
        executable: *executable,
        checksum: Checksum::from_digest(*checksum.digest()),
    };
    Ok(TreeHold::Stored(store.ensure(
        &variant,
        source.as_ref(),
        &never,
    )?))
}

/// Once fetched, each entry names a regular file of the tree: a stored asset
/// answers from its recorded file list; a `local` asset is stat'd, its kind
/// (file or directory) checked against the entry's path, then the file
/// itself. Nothing in a tree may be a symlink.
fn check_entries(m: &Manifest, tree: &PluginAssets) -> anyhow::Result<()> {
    let refuse = |detail: String| -> anyhow::Error {
        anyhow::anyhow!("plugin {:?} (manifest {}): {detail}", m.name, m.src)
    };
    for entry in &m.entries {
        let path = &entry.path;
        let hold = tree.get(path.asset()).ok_or_else(|| {
            refuse(format!(
                "entries.{} names asset {}, which was not fetched",
                entry.kind,
                path.asset()
            ))
        })?;
        match hold {
            TreeHold::Stored(held) => {
                let kind = if held.is_archive() {
                    AssetKind::Archive
                } else {
                    AssetKind::File
                };
                path.check_kind(kind)
                    .map_err(|e| refuse(path_kind_message(entry.kind, path, e)))?;
                if hold.path_of(path.relpath()).is_none() {
                    return Err(refuse(format!(
                        "entries.{} names {path}, which is not a file of asset {}",
                        entry.kind,
                        path.asset()
                    )));
                }
            }
            TreeHold::Local(root) => {
                let kind = match local_kind(root)? {
                    Some(kind) => kind,
                    None => {
                        return Err(refuse(format!(
                            "entries.{} names {path}, but local asset {} ({}) is missing, or \
                             not a regular file or a directory",
                            entry.kind,
                            path.asset(),
                            root.display()
                        )));
                    }
                };
                path.check_kind(kind)
                    .map_err(|e| refuse(path_kind_message(entry.kind, path, e)))?;
                let file = hold.path_of(path.relpath()).unwrap_or_else(|| root.clone());
                if local_kind(&file)? != Some(AssetKind::File) {
                    return Err(refuse(format!(
                        "entries.{} names {path}, which is not a regular file ({})",
                        entry.kind,
                        file.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// What a `local` path is, not following a symlink: a file, a directory, or
/// (`None`) anything else, a symlink included. A missing path is an error.
fn local_kind(path: &Path) -> anyhow::Result<Option<AssetKind>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    };
    Ok(if meta.is_file() {
        Some(AssetKind::File)
    } else if meta.is_dir() {
        Some(AssetKind::Archive)
    } else {
        None
    })
}

/// The plugin store under the heph user dir: `~/.heph/plugins/store`.
pub(super) fn user_store_root() -> anyhow::Result<PathBuf> {
    let user_dir = hcore::userdir::heph_user_dir().context("locating the plugin store")?;
    Ok(user_dir.join("plugins").join("store"))
}
