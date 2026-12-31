//! The engine's own `//@heph/plugin/<plugin>` packages: one target per file a
//! manifest plugin ships, `file@path=<asset>[/<relpath>]` (the address is
//! frozen; see [`hmodel::htaddr::plugin_file_addr`]).
//!
//! - **Resolved through `get` alone.** The packages list no target and are not
//!   listed themselves, so `heph query //...` never enumerates them: listing an
//!   archive asset's files would need its download.
//! - **Refused at the call, naming the path:** a path outside the plugin-path
//!   grammar, an unknown asset, an archive asset without a relpath, a relpath
//!   on a file asset. A missing file or a directory inside an archive asset
//!   fails when the consuming target is staged: the asset may not be fetched
//!   before then.
//! - **A `local` asset's file** is read in place on every run of its target,
//!   and never cached. Each segment of its path is looked up byte for byte in
//!   its directory's listing, and every such listing must follow the tree
//!   rules. The file is hashed like an `@heph/fs:file`.
//! - **Config** holds the plugin name and the path, never an absolute path or
//!   a digest (pinned by `asset_target_config_golden`); the driver resolves the
//!   asset through the plugin's loaded manifest.
//!
//! The component is the engine's, registered under the reserved plugin name
//! `plugin` (no manifest or builtin can take it), so its driver is `plugin`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use anyhow::Context as _;
use async_trait::async_trait;
use futures::future::BoxFuture;
use hcore::hartifactcontent::{Content as HContent, WalkEntry, WalkEntryKind};
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hmodel::htaddr::{PLUGIN_FILE_ARG, PLUGIN_FILE_TARGET, plugin_of_package};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse,
    outputartifact::{self, OutputArtifact},
    targetdef::{
        Output, TargetDef,
        path::{CodegenMode, Content, Path},
    },
};
use hplugin::provider::{
    ConfigRequest as ProviderConfigRequest, ConfigResponse as ProviderConfigResponse, GetError,
    GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse,
    ProbeRequest, ProbeResponse, TargetSpec,
};
use hplugin_store::{
    DecodedFile, HeldAsset, NodeKind, Store, StoreKey, TreeViolation, Variant, check_tree,
};

use crate::engine::plugin_load::stored_variant;
use crate::engine::plugin_manifest::{
    AssetKind, Manifest, ManifestBase, PathKindError, Platform, PluginPath,
};

mod ctx_asset;
mod fetches;
mod report;
pub(crate) use ctx_asset::PluginAssetReader;
pub(crate) use fetches::AssetFetches;
use fetches::Lazy;
use report::Who;
pub(crate) use report::waiting;

/// The reserved plugin name the engine registers this component under; its
/// driver is reachable by the same name.
pub(crate) const PLUGIN_FILES_PLUGIN: &str = "plugin";

/// Config key: the plugin whose file the target is.
pub(crate) const CONFIG_PLUGIN: &str = "plugin";
/// Config key: the plugin path, `<asset>` or `<asset>/<relpath>`.
pub(crate) const CONFIG_PATH: &str = "path";

/// Where a plugin file lands in a consumer's sandbox:
/// `__heph/plugin/<plugin>/<path>`. Sandbox-relative, so no store path
/// reaches an argv, an env or an output.
pub(crate) fn out_path(plugin: &str, path: &PluginPath) -> String {
    format!("__heph/plugin/{plugin}/{}", path.as_str())
}

/// A stored (`url`) asset file's hashout. It binds where the file lands to what
/// the manifest pins. Built like [`hwalk::fs_entry_hashout`]: a domain
/// tag, the out\_path (plugin, asset and relpath), NUL, then the hex digest of
/// the variant's store-key preimage (encoding, executable, checksum, the
/// decoders' unpack versions). It never holds the url or the downloaded
/// bytes. So a consumer's key is computed with no download, a moved mirror
/// keeps it, and a downstream cache hit fetches nothing.
///
/// Frozen: pinned by `asset_hashout_pinned`.
pub(crate) fn stored_hashout(out_path: &str, key: &StoreKey) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(b"plugin_asset\0");
    h.update(out_path.as_bytes());
    h.update(b"\0");
    h.update(hex::encode(key.digest()).as_bytes());
    format!("{:x}", h.digest())
}

/// A stored asset's file as a consumer reads it: the store entry the
/// variant keys, fetched before the consumer is staged ([`Self::pending`])
/// and read from that entry's recorded file list.
struct StoredFile {
    plugin: String,
    /// The plugin path, for messages.
    path: String,
    /// The file's name in `<key>.files`: the relpath, or the file token for
    /// a file asset.
    entry: String,
    out_path: String,
    hashout: String,
    /// From the same read of the manifest as the hashout, so the staged bytes
    /// are the ones the hashout names.
    variant: Variant,
    lazy: Lazy,
    store: Store,
    fetches: Arc<AssetFetches>,
    /// The entry, once fetched.
    held: Arc<OnceLock<Arc<HeldAsset>>>,
}

impl StoredFile {
    /// The fetched entry and this file's record in it.
    fn held(&self) -> anyhow::Result<(&HeldAsset, &DecodedFile)> {
        let held = self.held.get().with_context(|| {
            format!(
                "plugin {} file {:?}: read before its asset was fetched",
                self.plugin, self.path
            )
        })?;
        let file = held
            .file(&self.entry)
            .with_context(|| missing_in_asset(&self.plugin, &self.path))?;
        Ok((held, file))
    }

    fn open(&self) -> anyhow::Result<(std::fs::File, u64, bool)> {
        let (held, file) = self.held()?;
        let on_disk = held.path_of(file);
        let f = std::fs::File::open(&on_disk)
            .with_context(|| format!("open plugin file {}", on_disk.display()))?;
        let size = f
            .metadata()
            .with_context(|| format!("stat plugin file {}", on_disk.display()))?
            .len();
        Ok((f, size, file.executable))
    }
}

/// A plugin path whose asset holds no regular file by that name: a missing
/// file, or a directory.
fn missing_in_asset(plugin: &str, path: &str) -> String {
    format!(
        "plugin {plugin} has no file {path:?}: its asset holds no regular file at that path \
         (paths match byte for byte)"
    )
}

impl HContent for StoredFile {
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        Ok(Box::new(self.open()?.0))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let (data, size, x) = self.open()?;
        Ok(Box::new(std::iter::once(Ok(WalkEntry {
            path: std::path::PathBuf::from(&self.out_path),
            kind: WalkEntryKind::File {
                data: Box::new(data),
                x,
                size,
            },
        }))))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.hashout.clone())
    }

    /// One file, at its out\_path: known without the fetch.
    fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
        Ok(vec![std::path::PathBuf::from(&self.out_path)])
    }

    /// The fetch, unless done: once per engine for the variant, shared with
    /// every other consumer. Then the file is looked up byte for byte in the
    /// entry's recorded list, and must be a regular file. The filesystem is
    /// not asked, because APFS is case-insensitive. Every failure happens
    /// here, before the consumer's run, so nothing is cached.
    fn pending(&self) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
        if self.held.get().is_some() {
            return None;
        }
        let (fetches, store) = (Arc::clone(&self.fetches), self.store.clone());
        let (variant, lazy) = (self.variant, self.lazy.clone());
        let held = Arc::clone(&self.held);
        let (plugin, path, entry) = (self.plugin.clone(), self.path.clone(), self.entry.clone());
        Some(Box::pin(async move {
            // Asked here, on the task that waits: `Who::current` is its target.
            let fetch = fetches.ensure(&store, variant, lazy, Who::current());
            let asset = fetch
                .await
                .with_context(|| format!("plugin {plugin} file {path:?}: fetching its asset"))?;
            if asset.file(&entry).is_none() {
                anyhow::bail!(missing_in_asset(&plugin, &path));
            }
            let _first = held.set(asset);
            Ok(())
        }))
    }
}

/// What the engine keeps of a loaded manifest plugin to resolve its files:
/// the manifest as read at load, the base its relative urls resolve against,
/// and the platform whose variants are selected. The hashout and the staging
/// both come from this one read of the manifest.
#[derive(Debug)]
pub(crate) struct LoadedPlugin {
    pub manifest: Manifest,
    pub base: ManifestBase,
    pub platform: Platform,
}

/// Every loaded manifest plugin's files, by plugin name. Filled once per
/// plugin by the load; read by the provider and the driver.
#[derive(Debug, Default)]
pub(crate) struct PluginFiles {
    plugins: RwLock<HashMap<String, Arc<LoadedPlugin>>>,
    /// The plugin store the load used, where lazy assets are fetched to.
    store: OnceLock<Store>,
    /// This engine's lazy fetches. They hold each fetched asset until the
    /// engine ends, so no `gc` removes it while a run uses it.
    fetches: Arc<AssetFetches>,
    /// The engine's requests, which hear of a download a plugin asked for.
    requests: crate::engine::request_state::RequestRegistry,
    /// How many artifacts (and so hashouts) were built, for the counter
    /// tests.
    #[cfg(any(test, feature = "test-support"))]
    built: std::sync::atomic::AtomicUsize,
}

/// What an engine did for plugin files so far; see
/// [`crate::engine::Engine::plugin_file_counters`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginFileCounters {
    /// Plugin file artifacts built, each computing one hashout.
    pub artifacts: usize,
    /// Lazy asset fetches started, each reaching the plugin store.
    pub fetches: usize,
}

impl PluginFiles {
    pub(crate) fn new(requests: crate::engine::request_state::RequestRegistry) -> Self {
        Self {
            requests,
            ..Self::default()
        }
    }

    pub(crate) fn insert(&self, name: String, plugin: Arc<LoadedPlugin>) {
        if let Ok(mut plugins) = self.plugins.write() {
            plugins.insert(name, plugin);
        }
    }

    /// Holds `variant`'s store entry for a plugin that asked for its own
    /// asset, through this engine's lazy fetches (once per engine, shared, a
    /// failure not kept). Drop the future to stop waiting.
    pub(crate) fn fetch(
        &self,
        variant: Variant,
        lazy: Lazy,
    ) -> anyhow::Result<BoxFuture<'static, anyhow::Result<Arc<HeldAsset>>>> {
        let store = self
            .store
            .get()
            .context("internal: manifest plugins were loaded with no plugin store")?;
        let who = Who::every_request(&self.requests);
        Ok(self.fetches.ensure(store, variant, lazy, who))
    }

    /// The store lazy assets are fetched to: the load's. Set before the
    /// first plugin is inserted; a second load keeps the first store.
    pub(crate) fn set_store(&self, store: Store) {
        let _first = self.store.set(store);
    }

    pub(crate) fn get(&self, name: &str) -> Option<Arc<LoadedPlugin>> {
        self.plugins.read().ok()?.get(name).cloned()
    }

    /// The files and directories that define the loaded manifest plugins, so
    /// that a change to one changes the plugin: each `path:` manifest's file
    /// and each of its `local` variants (every platform's), resolved. A `url:`
    /// manifest is immutable and adds no path. Sorted, without duplicates.
    pub(crate) fn local_paths(&self) -> Vec<std::path::PathBuf> {
        use crate::engine::plugin_manifest::VariantSource;
        let Ok(plugins) = self.plugins.read() else {
            return Vec::new();
        };
        let mut out: Vec<_> = plugins
            .values()
            .filter_map(|loaded| match &loaded.base {
                ManifestBase::Path(manifest) => Some((loaded, manifest)),
                ManifestBase::Url(_) => None,
            })
            .flat_map(|(loaded, manifest)| {
                let locals = loaded
                    .manifest
                    .assets
                    .values()
                    .flat_map(|asset| asset.variants())
                    .filter_map(|variant| match &variant.source {
                        VariantSource::Local { path } => Some(
                            crate::engine::plugin_manifest::url::resolve_local(path, manifest),
                        ),
                        VariantSource::Url { .. } => None,
                    });
                std::iter::once(manifest.clone()).chain(locals)
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The plugin store the load used; `None` before any manifest plugin
    /// was loaded.
    pub(crate) fn store(&self) -> Option<&Store> {
        self.store.get()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn counters(&self) -> PluginFileCounters {
        PluginFileCounters {
            artifacts: self.built.load(std::sync::atomic::Ordering::SeqCst),
            fetches: self.fetches.started(),
        }
    }

    /// The artifact of `plugin`'s file `path`, or for a `local` asset what
    /// to read to build it. A `url` asset's artifact comes from the plugin's
    /// manifest alone: nothing is downloaded or read from the store here, so
    /// a consumer's key needs no download, and its bytes are fetched when a
    /// consumer is staged ([`StoredFile::pending`]).
    fn plan(&self, plugin: &str, path: &str) -> anyhow::Result<Plan> {
        let loaded = self
            .get(plugin)
            .with_context(|| format!("no plugin named {plugin:?} is loaded from a manifest"))?;
        let parsed = resolve_in(&loaded, plugin, path)?;
        #[cfg(any(test, feature = "test-support"))]
        self.built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let selected = loaded
            .manifest
            .select_asset(parsed.asset(), &loaded.platform, &loaded.base)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        let out_path = out_path(plugin, &parsed);
        let lazy = match Lazy::new(plugin, parsed.asset(), &selected.source) {
            Ok(lazy) => lazy,
            Err(root) => {
                return Ok(Plan::Local(LocalFile {
                    plugin: plugin.to_owned(),
                    path: parsed,
                    root,
                    out_path,
                }));
            }
        };
        let variant = stored_variant(selected.variant)
            .context("internal: a stored variant with no known encoding")?;
        let store = self
            .store
            .get()
            .context("internal: manifest plugins were loaded with no plugin store")?
            .clone();
        let hashout = stored_hashout(&out_path, &variant.key());
        let file = StoredFile {
            plugin: plugin.to_owned(),
            path: path.to_owned(),
            entry: parsed
                .relpath()
                .unwrap_or(hplugin_store::FILE_TOKEN)
                .to_owned(),
            out_path: out_path.clone(),
            hashout: hashout.clone(),
            variant,
            lazy,
            store,
            fetches: Arc::clone(&self.fetches),
            held: Arc::default(),
        };
        Ok(Plan::Stored(OutputArtifact {
            group: String::new(),
            name: out_path.replace('/', "_"),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::InProcess(outputartifact::ContentInProcess {
                content: Arc::new(file),
            }),
            hashout,
        }))
    }

    /// `path` of `plugin`, checked against its manifest: everything that can
    /// be refused before the asset is fetched. `None` when no manifest plugin
    /// of that name is loaded.
    pub(crate) fn resolve(&self, plugin: &str, path: &str) -> Option<anyhow::Result<PluginPath>> {
        let loaded = self.get(plugin)?;
        Some(resolve_in(&loaded, plugin, path))
    }
}

fn resolve_in(loaded: &LoadedPlugin, plugin: &str, path: &str) -> anyhow::Result<PluginPath> {
    let parsed = PluginPath::parse(path)
        .map_err(|err| anyhow::anyhow!("plugin {plugin} has no file {path:?}: {err}"))?;
    let asset = loaded.manifest.assets.get(parsed.asset()).ok_or_else(|| {
        anyhow::anyhow!(
            "plugin {plugin} has no file {path:?}: it lists no asset {}",
            parsed.asset()
        )
    })?;
    // A `local` asset's kind is the filesystem's: checked once it is read.
    if let Some(kind) = asset.kind() {
        check_kind(plugin, &parsed, kind)?;
    }
    Ok(parsed)
}

/// `path` names a file of an asset of `kind`: no relpath on a file asset, one
/// on an archive asset (or a `local` directory).
fn check_kind(plugin: &str, path: &PluginPath, kind: AssetKind) -> anyhow::Result<()> {
    let Err(err) = path.check_kind(kind) else {
        return Ok(());
    };
    let asset = path.asset();
    anyhow::bail!(match err {
        PathKindError::ArchiveWithoutRelpath => format!(
            "plugin {plugin} has no file {path:?}: {asset} is an archive asset; name a file \
             inside it, {asset}/<relpath>",
            path = path.as_str()
        ),
        PathKindError::RelpathOnFile => format!(
            "plugin {plugin} has no file {path:?}: {asset} is a file asset; name it {asset}",
            path = path.as_str()
        ),
    })
}

/// What a plugin file target produces: a stored asset's artifact, known from
/// the manifest, or a `local` file still to be read.
enum Plan {
    Stored(OutputArtifact),
    Local(LocalFile),
}

/// A file of a `local` asset, used in place. It is read, checked and hashed on
/// every run of its target and never cached, so an author's edit takes effect
/// on the next run.
struct LocalFile {
    plugin: String,
    path: PluginPath,
    /// The asset's `local` path: a file, or a directory for a tree.
    root: std::path::PathBuf,
    out_path: String,
}

impl LocalFile {
    /// The artifact, like an `@heph/fs:file`'s: the content hash of the bytes
    /// and the exec bit, bound to the out\_path by [`hwalk::fs_entry_hashout`].
    /// Blocking: it lists and reads the filesystem.
    fn artifact(self) -> anyhow::Result<OutputArtifact> {
        let (file, x) = local_file(&self.plugin, &self.path, &self.root)?;
        let content = hwalk::file_hashout(&file, x)?;
        let hashout = hwalk::fs_entry_hashout(&self.out_path, &content);
        let source_path = file
            .to_str()
            .with_context(|| {
                format!(
                    "plugin {} file {}: path is not UTF-8",
                    self.plugin,
                    file.display()
                )
            })?
            .to_owned();
        Ok(OutputArtifact {
            group: String::new(),
            name: self.out_path.replace('/', "_"),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::File(outputartifact::ContentFile {
                source_path,
                out_path: self.out_path,
                x,
                // The author's file, in place for the build: read by path,
                // never packed into the cache.
                passthrough: true,
            }),
            hashout,
        })
    }
}

/// The on-disk file `path` names in a `local` asset at `root`, and its exec
/// bit. The asset's kind (file or directory) is checked against the path.
/// Then each relpath segment is looked up byte for byte in its directory's
/// listing: APFS is case-insensitive, so a stat would let `Build.sh` reach
/// `build.sh`. Every listing on the way must follow the tree rules, so a
/// collision in a parent is caught as well as one in the leaf. Nothing on
/// the path may be a symlink.
fn local_file(
    plugin: &str,
    path: &PluginPath,
    root: &std::path::Path,
) -> anyhow::Result<(std::path::PathBuf, bool)> {
    use std::os::unix::fs::PermissionsExt as _;
    let asset = path.asset();
    let stat = |p: &std::path::Path| match std::fs::symlink_metadata(p) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
    };
    let missing = || anyhow::anyhow!(missing_in_asset(plugin, path.as_str()));
    let meta = stat(root)?
        .filter(|m| m.is_file() || m.is_dir())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "plugin {plugin} has no file {:?}: local asset {asset} ({}) is missing, or not a \
                 regular file or a directory: a `path:` plugin has only what was built beside its \
                 manifest, so build it there, or use a released plugin",
                path.as_str(),
                root.display()
            )
        })?;
    let kind = if meta.is_dir() {
        AssetKind::Archive
    } else {
        AssetKind::File
    };
    check_kind(plugin, path, kind)?;
    let Some(relpath) = path.relpath() else {
        return Ok((root.to_path_buf(), meta.permissions().mode() & 0o111 != 0));
    };
    let mut dir = root.to_path_buf();
    let mut segments = relpath.split('/').peekable();
    while let Some(segment) = segments.next() {
        let mut found = None;
        let mut nodes: Vec<(String, NodeKind)> = Vec::new();
        for entry in std::fs::read_dir(&dir).with_context(|| format!("list {}", dir.display()))? {
            let entry = entry.with_context(|| format!("list {}", dir.display()))?;
            let ty = entry
                .file_type()
                .with_context(|| format!("stat {}", entry.path().display()))?;
            let kind = if ty.is_file() {
                NodeKind::File
            } else if ty.is_dir() {
                NodeKind::Dir
            } else if ty.is_symlink() {
                NodeKind::Symlink
            } else {
                NodeKind::Other
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                let violation = TreeViolation::NotUtf8 {
                    raw: name.as_encoded_bytes().to_vec(),
                };
                anyhow::bail!(local_tree_refusal(plugin, path, &dir, root, &violation));
            };
            if name == segment {
                found = Some(kind);
            }
            nodes.push((name.to_owned(), kind));
        }
        check_tree(nodes.iter().map(|(n, k)| (n.as_str(), *k)))
            .map_err(|v| anyhow::anyhow!(local_tree_refusal(plugin, path, &dir, root, &v)))?;
        dir.push(segment);
        let want = if segments.peek().is_some() {
            NodeKind::Dir
        } else {
            NodeKind::File
        };
        if found != Some(want) {
            return Err(missing());
        }
    }
    let meta = stat(&dir)?
        .filter(std::fs::Metadata::is_file)
        .ok_or_else(missing)?;
    Ok((dir, meta.permissions().mode() & 0o111 != 0))
}

/// A `local` asset directory on a plugin path that breaks the tree rules.
fn local_tree_refusal(
    plugin: &str,
    path: &PluginPath,
    dir: &std::path::Path,
    root: &std::path::Path,
    violation: &TreeViolation,
) -> String {
    let within = dir.strip_prefix(root).unwrap_or(dir);
    let shown = if within.as_os_str().is_empty() {
        path.asset().to_owned()
    } else {
        format!("{}/{}", path.asset(), within.display())
    };
    format!(
        "plugin {plugin} file {:?}: local asset directory {shown} ({}) {violation}",
        path.as_str(),
        dir.display()
    )
}

/// The provider of every `@heph/plugin/<plugin>` package: `get` only.
pub(crate) struct Provider {
    files: Arc<PluginFiles>,
}

impl Provider {
    pub(crate) fn new(files: Arc<PluginFiles>) -> Self {
        Self { files }
    }
}

impl hplugin::provider::Provider for Provider {
    fn config(&self, _req: ProviderConfigRequest) -> anyhow::Result<ProviderConfigResponse> {
        Ok(ProviderConfigResponse {
            name: String::new(),
        })
    }

    fn address_args(&self) -> Vec<String> {
        vec![PLUGIN_FILE_ARG.to_owned()]
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            Ok(Box::new(std::iter::empty())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    /// Lists no package: a plugin's files are reached by address only.
    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            Ok(Box::new(std::iter::empty())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            let Some(plugin) = plugin_of_package(req.addr.package.as_str()) else {
                return Err(GetError::NotFound);
            };
            if req.addr.name != PLUGIN_FILE_TARGET {
                return Err(GetError::NotFound);
            }
            let Some(path) = req.addr.args.get(PLUGIN_FILE_ARG) else {
                return Err(GetError::Other(anyhow::anyhow!(
                    "{}: a plugin file names its path, {}@{PLUGIN_FILE_ARG}=<asset>[/<relpath>]",
                    req.addr,
                    PLUGIN_FILE_TARGET
                )));
            };
            let Some(resolved) = self.files.resolve(plugin, path) else {
                return Err(GetError::Other(anyhow::anyhow!(
                    "{}: no plugin named {plugin:?} is loaded from a manifest",
                    req.addr
                )));
            };
            let resolved = resolved.map_err(GetError::Other)?;
            Ok(GetResponse {
                meta: None,
                target_spec: TargetSpec {
                    addr: req.addr.clone(),
                    driver: PLUGIN_FILES_PLUGIN.to_owned(),
                    config: spec_config(plugin, resolved.as_str()),
                    ..Default::default()
                },
            })
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// A plugin file target's config: the plugin name and the path, nothing else.
fn spec_config(plugin: &str, path: &str) -> HashMap<String, Value> {
    HashMap::from([
        (CONFIG_PLUGIN.to_owned(), Value::String(plugin.to_owned())),
        (CONFIG_PATH.to_owned(), Value::String(path.to_owned())),
    ])
}

/// The parsed def: what the run resolves again through the plugin's tree.
#[derive(Debug, serde::Serialize)]
struct PluginFileDef {
    plugin: String,
    path: String,
}

/// The driver of plugin file targets. Never cached (`TargetDef.cache` stays
/// off): a `url` asset's bytes live in the plugin store, a `local` one's in
/// place.
pub(crate) struct Driver {
    files: Arc<PluginFiles>,
}

impl Driver {
    pub(crate) fn new(files: Arc<PluginFiles>) -> Self {
        Self { files }
    }
}

fn config_str<'a>(config: &'a HashMap<String, Value>, key: &str) -> anyhow::Result<&'a str> {
    match config.get(key) {
        Some(Value::String(s)) => Ok(s),
        _ => anyhow::bail!("plugin file target: config {key:?} is not a string"),
    }
}

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: String::new(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let config = &req.target_spec.config;
        let plugin = config_str(config, CONFIG_PLUGIN)?;
        let path = config_str(config, CONFIG_PATH)?;
        let resolved = self
            .files
            .resolve(plugin, path)
            .with_context(|| format!("no plugin named {plugin:?} is loaded from a manifest"))??;
        // The def hash is the config alone. What the plugin ships is in the
        // artifact's hashout, which every consumer's key holds.
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(b"plugin_file\0");
        h.update(plugin.as_bytes());
        h.update(b"\0");
        h.update(path.as_bytes());
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(PluginFileDef {
                    plugin: plugin.to_owned(),
                    path: path.to_owned(),
                }),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out_path(plugin, &resolved)),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
                hash: format!("{:x}", h.digest()).into_bytes(),
                // Not in `hash` above: resources reach no key. The run costs
                // almost nothing, like `fs`: a url asset's fetch is awaited
                // before admission, under the store's download gate, and a
                // local asset's run reads one file. The target is synthetic,
                // so nothing declares a cost and the advertised 0 holds.
                resources: hplugin::driver::Resources::default()
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::VIEW_CPU,
                    )
                    .context("plugin file resources")?,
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
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let def = req.target.def::<PluginFileDef>();
        let artifact = match self.files.plan(&def.plugin, &def.path)? {
            Plan::Stored(artifact) => artifact,
            Plan::Local(file) => hcore::blocking::run(move || file.artifact()).await?,
        };
        Ok(RunResponse {
            artifacts: vec![artifact],
            host_paths: Vec::new(),
            sandbox_cleanup: None,
            sandbox_guards: Vec::new(),
        })
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("a plugin file has no shell")
    }
}

/// The config a [`spec_config`] writes, `key=value` sorted by key, for the
/// golden test.
#[cfg(test)]
fn shown_config(plugin: &str, path: &str) -> Vec<String> {
    let mut shown: Vec<String> = spec_config(plugin, path)
        .into_iter()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={other:?}"),
        })
        .collect();
    shown.sort();
    shown
}

#[cfg(test)]
mod tests;
