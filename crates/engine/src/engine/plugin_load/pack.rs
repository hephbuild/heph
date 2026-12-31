//! `heph tool plugin pack`: a development manifest's `local` assets
//! published as files beside an all-`url` manifest, ready to upload
//! together.
//!
//! - Each `local` variant becomes one file named
//!   `plugin-<plugin>-<asset>[_<os>_<arch>].<ext>`. A directory becomes a
//!   `tar+zstd` (or `tar`) and is held to every tree rule. A file becomes a
//!   `zstd`, with `executable` from its mode.
//! - The published manifest is `plugin-<plugin>.json`, with relative urls
//!   (absolute ones under `--base-url`), encodings and checksums filled in,
//!   at `manifest: 1`; its own checksum goes to `plugin-<plugin>.json.sha256`.
//! - A variant at an absolute `https` url is copied into it as written and not
//!   fetched: it is another project's file, which its checksum pins.
//! - `host` and `entries` are copied as written, so an entry keeps its form.
//!   The `requires` of `core.native` may be left out: it is read from this
//!   platform's library, which also has to agree with one that is written.
//! - A key this heph does not know is refused, at any level. A loader ignores
//!   it, so only `pack` can tell the author about a misspelled one.
//! - Everything is checked before the first file is written: the parse, the
//!   publisher's lists ([`Manifest::check_publishable`]), the tree rules, the
//!   output names, what the library requires, and the published manifest
//!   itself, parsed back.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use hplugin_abi::protocol::Requires;
use hplugin_store::{MAX_ASSET_BYTES, MAX_ASSET_ENTRIES, NodeKind, TreeViolation, check_tree};
use serde_json::{Map, Value};

use super::manifest::{
    self, CORE_NATIVE, Encoding, FORMAT_VERSION, Manifest, ManifestBase, ManifestOrigin, Platform,
    VariantSource,
};
use crate::engine::plugin_host::{LibraryRequires, library_requires};

/// How `pack` writes a `local` directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirEncoding {
    /// `tar+zstd`, the default.
    #[default]
    TarZstd,
    /// `tar`, uncompressed.
    Tar,
}

impl DirEncoding {
    fn encoding(self) -> Encoding {
        match self {
            Self::TarZstd => Encoding::TarZstd,
            Self::Tar => Encoding::Tar,
        }
    }
}

/// Where and how `pack` writes.
#[derive(Debug, Clone)]
pub struct PackOptions {
    /// The directory the published manifest and its files go to.
    pub out: PathBuf,
    pub dir_encoding: DirEncoding,
    /// Published in place of the development manifest's `version`.
    pub version: Option<String>,
    /// Absolute urls under this base instead of relative ones.
    pub base_url: Option<String>,
}

/// One file `pack` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedFile {
    pub path: PathBuf,
    /// What it is: an asset variant, the manifest, or its checksum.
    pub role: PackedRole,
}

/// What a [`PackedFile`] holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackedRole {
    Asset {
        name: String,
        platform: Option<Platform>,
        encoding: Encoding,
        checksum: String,
    },
    Manifest {
        checksum: String,
    },
    Checksum,
}

/// What `pack` wrote.
#[derive(Debug)]
pub struct Packed {
    pub name: String,
    pub version: String,
    /// The published manifest.
    pub manifest: PathBuf,
    /// Its own checksum, the value a `.hephconfig` `url:` entry pins.
    pub checksum: String,
    /// Every file written, assets first in name and platform order, then the
    /// manifest and its checksum.
    pub files: Vec<PackedFile>,
    /// Publisher warnings on the published manifest: plain `http`, and a
    /// `requires` that the library was not asked about.
    pub warnings: Vec<String>,
    /// The full names of the hosts it runs on, except the engine's own, sorted.
    /// `pack` does not check what the plugin `requires` of them.
    pub other_hosts: Vec<String>,
}

/// The development manifest `pack` and `check` read for `path`: the file
/// itself, or in a directory the one file named `plugin.json` or
/// `plugin-*.json`.
pub fn find_manifest(path: &Path) -> anyhow::Result<PathBuf> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_dir() {
        return Ok(path.to_path_buf());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(path).with_context(|| format!("listing {}", path.display()))? {
        let entry = entry.with_context(|| format!("listing {}", path.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_manifest =
            name == "plugin.json" || (name.starts_with("plugin-") && name.ends_with(".json"));
        if is_manifest && entry.file_type().is_ok_and(|t| t.is_file()) {
            found.push(name.to_owned());
        }
    }
    found.sort_unstable();
    match found.as_slice() {
        [one] => Ok(path.join(one)),
        [] => anyhow::bail!(
            "{} holds no plugin manifest (plugin.json or plugin-<name>.json); pass the manifest \
             file",
            path.display()
        ),
        many => anyhow::bail!(
            "{} holds {} plugin manifests ({}); pass the one to use",
            path.display(),
            many.len(),
            many.join(", ")
        ),
    }
}

/// One output `pack` plans: a `local` variant and the file it becomes.
#[derive(Debug)]
struct Planned {
    asset: String,
    platform: Option<Platform>,
    source: PathBuf,
    encoding: Encoding,
    executable: bool,
    file: String,
    /// A directory's files, `(relpath, path)`, sorted by relpath.
    members: Vec<(String, PathBuf)>,
    /// How much its files hold.
    bytes: u64,
}

/// What `pack` compresses with. The level is high because a plugin is packed
/// once and fetched by everybody. Level 19 saves about 1 % more, but takes a
/// quarter more time.
///
/// The window covers all of `bytes`, up to the most that heph decodes. It is
/// no larger, because heph needs its size in memory to load the plugin.
fn compression(bytes: u64) -> archive::Zstd {
    // 2^10 is zstd's smallest window, and 2^27 the largest that decoders take
    // by default.
    let log = bytes.max(1).ilog2() + 1;
    archive::Zstd {
        level: 18,
        long_window: Some(log.clamp(10, 27)),
    }
}

/// `plugin-<plugin>-<asset>[_<os>_<arch>].<ext>`.
pub fn asset_file_name(
    plugin: &str,
    asset: &str,
    platform: Option<&Platform>,
    encoding: Encoding,
) -> String {
    let ext = match encoding {
        Encoding::Zstd => "zst",
        Encoding::TarZstd => "tar.zst",
        Encoding::Tar => "tar",
        Encoding::Identity => "bin",
        Encoding::Gzip => "gz",
        Encoding::TarGzip => "tar.gz",
        Encoding::Zip => "zip",
    };
    match platform {
        Some(p) => format!("plugin-{plugin}-{asset}_{}_{}.{ext}", p.os, p.arch),
        None => format!("plugin-{plugin}-{asset}.{ext}"),
    }
}

/// `plugin-<plugin>.json`.
pub fn manifest_file_name(plugin: &str) -> String {
    format!("plugin-{plugin}.json")
}

fn prefix(m: &Manifest) -> String {
    format!("plugin {:?} (manifest {})", m.name, m.src)
}

/// Publishes the development manifest at `manifest_path` (see the module
/// docs). Nothing is written unless every check passes.
pub fn pack(manifest_path: &Path, opts: &PackOptions) -> anyhow::Result<Packed> {
    // Absolute, so a `local: "."` beside a bare `plugin.json` has a parent.
    let manifest_path = &std::path::absolute(manifest_path)
        .with_context(|| format!("resolving {}", manifest_path.display()))?;
    let src = manifest_path.display().to_string();
    let bytes =
        std::fs::read(manifest_path).with_context(|| format!("reading plugin manifest {src}"))?;
    let mut m = manifest::parse_manifest_bytes(&bytes, &src, ManifestOrigin::Pack)?;
    m.check_known_keys()?;
    m.check_publishable(None)?;
    let mut raw: Map<String, Value> =
        serde_json::from_slice(&bytes).with_context(|| format!("reading plugin manifest {src}"))?;
    if let Some(version) = &opts.version {
        m.version.clone_from(version);
        raw.insert("version".to_owned(), Value::from(version.as_str()));
    }

    // Left out of a `local: "."` tree: the manifest and pack's own output.
    let excluded: Vec<PathBuf> = [manifest_path, opts.out.as_path()]
        .into_iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    let plan = plan(&m, manifest_path, opts.dir_encoding, &excluded)?;
    let unchecked = fill_requires(&m, manifest_path, &mut raw)?;

    let out_manifest = opts.out.join(manifest_file_name(&m.name));
    let url_of = |file: &str| match &opts.base_url {
        Some(base) => format!("{}/{file}", base.trim_end_matches('/')),
        None => file.to_owned(),
    };
    // The published manifest, checked before anything is written: the
    // checksums are placeholders until the files exist.
    let placeholder = format!("sha256:{}", "0".repeat(64));
    let draft = published(&raw, &plan, &url_of, |_| placeholder.as_str())?;
    check_published(&draft, &out_manifest)?;

    std::fs::create_dir_all(&opts.out)
        .with_context(|| format!("creating {}", opts.out.display()))?;
    let mut files = Vec::with_capacity(plan.len() + 2);
    let mut checksums = Vec::with_capacity(plan.len());
    for p in &plan {
        let path = opts.out.join(&p.file);
        write_asset(p, &path).with_context(|| {
            format!(
                "{}: writing asset {} to {}",
                prefix(&m),
                p.asset,
                path.display()
            )
        })?;
        let checksum = sha256_file(&path)?;
        checksums.push(checksum.clone());
        files.push(PackedFile {
            path,
            role: PackedRole::Asset {
                name: p.asset.clone(),
                platform: p.platform.clone(),
                encoding: p.encoding,
                checksum,
            },
        });
    }
    let text = published(&raw, &plan, &url_of, |i| {
        checksums
            .get(i)
            .map_or(placeholder.as_str(), String::as_str)
    })?;
    let mut warnings = check_published(&text, &out_manifest)?;
    warnings.extend(unchecked);
    std::fs::write(&out_manifest, &text)
        .with_context(|| format!("writing {}", out_manifest.display()))?;
    let checksum = sha256_bytes(text.as_bytes());
    let sidecar = opts
        .out
        .join(format!("{}.sha256", manifest_file_name(&m.name)));
    std::fs::write(&sidecar, format!("{checksum}\n"))
        .with_context(|| format!("writing {}", sidecar.display()))?;
    files.push(PackedFile {
        path: out_manifest.clone(),
        role: PackedRole::Manifest {
            checksum: checksum.clone(),
        },
    });
    files.push(PackedFile {
        path: sidecar,
        role: PackedRole::Checksum,
    });
    Ok(Packed {
        name: m.name.clone(),
        version: m.version.clone(),
        manifest: out_manifest,
        checksum,
        files,
        warnings,
        other_hosts: (m.hosts().iter())
            .map(|h| h.host.name.clone())
            .filter(|host| host != CORE_NATIVE)
            .collect(),
    })
}

/// Writes what a native plugin's library requires into the hosts of `raw` that
/// run it. Opening the library runs code from it. A `requires` that is already
/// there has to equal the library's. The returned warning says that the two
/// could not be compared.
fn fill_requires(
    m: &Manifest,
    manifest_path: &Path,
    raw: &mut Map<String, Value>,
) -> anyhow::Result<Option<String>> {
    // The parser ensures that all entries on `core.native` name one library and
    // have one `requires`, so the first entry stands for all.
    let Some(entry) = m.entries.iter().find(|e| e.host.name == CORE_NATIVE) else {
        return Ok(None);
    };
    let written = &entry.host.requires;
    let name = entry.path.asset();
    let asset = m
        .assets
        .get(name)
        .with_context(|| format!("{}: no asset {name}", prefix(m)))?;
    let is_url = |v: &manifest::Variant| matches!(v.source, VariantSource::Url { .. });
    if asset.variants().any(is_url) {
        anyhow::bail!(
            "{}: asset {name} is the plugin's library and has a url; pack reads what the library \
             requires from the file, so name it with local",
            prefix(m)
        );
    }
    let this = Platform::host();
    let variant = asset.select(&this);
    let (found, at) = match variant.and_then(|v| entry.local_file(v, manifest_path)) {
        Some(library) => {
            let found = library_requires(&library).with_context(|| prefix(m))?;
            (found, library.display().to_string())
        }
        None => {
            let platforms = asset.variants().filter_map(|v| v.platform.as_ref());
            let platforms: Vec<String> = platforms.map(ToString::to_string).collect();
            let found = LibraryRequires::NotOpened {
                why: format!("asset {name} has no variant for {this}"),
                pack_on: platforms.join(" or "),
            };
            (found, String::new())
        }
    };
    let written_requires = written.as_object().and_then(Requires::parse);
    let library = match found {
        LibraryRequires::Says(library) => library,
        LibraryRequires::NotOpened { why, pack_on } if written.is_null() => anyhow::bail!(
            "{}: host {CORE_NATIVE} has no requires, and pack cannot read it from the library: \
             {why}. Pack on {pack_on}",
            prefix(m)
        ),
        // A version string, from before the plugin protocol, or something else
        // that is no `requires`. No heph loads such a manifest.
        LibraryRequires::NotOpened { why, pack_on } if written_requires.is_none() => anyhow::bail!(
            "{}: host.requires is {written}, which is not what heph reads there, and pack cannot \
             read it from the library: {why}. Leave requires out, and pack on {pack_on}",
            prefix(m)
        ),
        LibraryRequires::NotOpened { why, .. } => {
            return Ok(Some(format!(
                "warning: {}: host.requires was not checked against the library: {why}",
                prefix(m)
            )));
        }
    };
    if written_requires.as_ref() == Some(&library) {
        return Ok(None);
    }
    let requires = library.to_json();
    if !written.is_null() {
        anyhow::bail!(
            "{}: host.requires is {written}, but the library {at} requires {requires}. Leave \
             requires out: pack reads it from the library",
            prefix(m)
        );
    }
    let mut hosts: Vec<&mut Value> = Vec::new();
    for (key, value) in raw.iter_mut() {
        match key.as_str() {
            "host" => hosts.push(value),
            "entries" => {
                let entries = value.as_object_mut().into_iter().flat_map(Map::values_mut);
                hosts.extend(entries.filter_map(|entry| entry.get_mut("host")));
            }
            _ => {}
        }
    }
    for host in hosts.into_iter().filter_map(Value::as_object_mut) {
        if host.get("name").and_then(Value::as_str) == Some(CORE_NATIVE) {
            host.insert("requires".to_owned(), requires.clone());
        }
    }
    Ok(None)
}

/// Every output, in asset and platform order, with its tree listed and
/// checked. Refuses a url that is not absolute `https`, an asset whose variants
/// mix files and directories, and two outputs with one file name.
fn plan(
    m: &Manifest,
    manifest_path: &Path,
    dir_encoding: DirEncoding,
    excluded: &[PathBuf],
) -> anyhow::Result<Vec<Planned>> {
    let mut plan = Vec::new();
    let mut names: BTreeMap<String, &str> = BTreeMap::new();
    for (name, asset) in &m.assets {
        let mut kind = None;
        for variant in asset.variants() {
            let (is_dir, local) = match &variant.source {
                VariantSource::Local { path } => {
                    let source = manifest::url::resolve_local(path, manifest_path);
                    let meta = std::fs::symlink_metadata(&source).with_context(|| {
                        let of = variant.platform.as_ref();
                        let of = of.map_or_else(String::new, |p| format!(" for {p}"));
                        format!(
                            "{}: local asset {name}{of} ({})",
                            prefix(m),
                            source.display()
                        )
                    })?;
                    if !meta.is_dir() && !meta.is_file() {
                        anyhow::bail!(
                            "{}: local asset {name} ({}) is not a regular file or a directory",
                            prefix(m),
                            source.display()
                        );
                    }
                    (meta.is_dir(), Some((source, meta)))
                }
                VariantSource::Url { url, .. } => {
                    let absolute = manifest::url::check_url(url).ok().flatten();
                    if absolute.is_none_or(|url| url.scheme() != "https") {
                        anyhow::bail!(
                            "{}: asset {name} has a url that is not an absolute https one; pack \
                             publishes a url as written. Write the file's https url, or name a \
                             file beside the manifest with local",
                            prefix(m)
                        );
                    }
                    let is_archive = variant.known_encoding().is_some_and(Encoding::is_archive);
                    (is_archive, None)
                }
            };
            if kind.is_some_and(|k| k != is_dir) {
                anyhow::bail!(
                    "{}: asset {name} mixes a file and a directory across its variants; the \
                     variants of an asset are all files or all directories",
                    prefix(m)
                );
            }
            kind = Some(is_dir);
            let Some((source, meta)) = local else {
                continue;
            };
            let (encoding, executable, (members, bytes)) = if is_dir {
                let listed = list_tree(&source, excluded).map_err(|e| match e {
                    ListError::Tree(v) => {
                        anyhow::anyhow!("{}: asset {name} ({}) {v}", prefix(m), source.display())
                    }
                    ListError::Other(e) => {
                        e.context(format!("{}: listing asset {name}", prefix(m)))
                    }
                })?;
                (dir_encoding.encoding(), false, listed)
            } else {
                use std::os::unix::fs::PermissionsExt as _;
                if meta.len() > MAX_ASSET_BYTES {
                    anyhow::bail!(
                        "{}: asset {name} ({}) is over 2 GiB, the most an asset holds",
                        prefix(m),
                        source.display()
                    );
                }
                (
                    Encoding::Zstd,
                    meta.permissions().mode() & 0o111 != 0,
                    (Vec::new(), meta.len()),
                )
            };
            let file = asset_file_name(&m.name, name, variant.platform.as_ref(), encoding);
            if let Some(first) = names.insert(file.clone(), name) {
                anyhow::bail!("pack: assets {first} and {name} both write {file}; rename one");
            }
            plan.push(Planned {
                asset: name.clone(),
                platform: variant.platform.clone(),
                source,
                encoding,
                executable,
                file,
                members,
                bytes,
            });
        }
    }
    Ok(plan)
}

#[derive(Debug)]
enum ListError {
    Tree(TreeViolation),
    Other(anyhow::Error),
}

impl From<std::io::Error> for ListError {
    fn from(e: std::io::Error) -> Self {
        Self::Other(e.into())
    }
}

/// Lists the directory `root` without following links, and leaves out
/// `excluded` (canonical paths). Checks the tree against the tree rules and
/// the asset caps. Returns its files, sorted by relpath, and their size.
fn list_tree(
    root: &Path,
    excluded: &[PathBuf],
) -> Result<(Vec<(String, PathBuf)>, u64), ListError> {
    let canon = std::fs::canonicalize(root)?;
    let mut nodes: Vec<(String, NodeKind)> = Vec::new();
    let mut files = Vec::new();
    let mut bytes: u64 = 0;
    let mut stack: Vec<(PathBuf, String)> = vec![(canon, String::new())];
    while let Some((dir, rel)) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if excluded.contains(&path) {
                continue;
            }
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                return Err(ListError::Tree(TreeViolation::NotUtf8 {
                    raw: os_name.as_encoded_bytes().to_vec(),
                }));
            };
            let relpath = if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            };
            let meta = std::fs::symlink_metadata(&path)?;
            let ty = meta.file_type();
            let kind = if ty.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files.push((relpath.clone(), path.clone()));
                NodeKind::File
            } else if ty.is_dir() {
                stack.push((path, relpath.clone()));
                NodeKind::Dir
            } else if ty.is_symlink() {
                NodeKind::Symlink
            } else {
                NodeKind::Other
            };
            nodes.push((relpath, kind));
        }
    }
    check_tree(nodes.iter().map(|(n, k)| (n.as_str(), *k))).map_err(ListError::Tree)?;
    if nodes.len() as u64 > MAX_ASSET_ENTRIES {
        return Err(ListError::Other(anyhow::anyhow!(
            "holds {} entries; an asset holds at most {}",
            nodes.len(),
            manifest::thousands(usize::try_from(MAX_ASSET_ENTRIES).unwrap_or(usize::MAX))
        )));
    }
    if bytes > MAX_ASSET_BYTES {
        return Err(ListError::Other(anyhow::anyhow!(
            "holds over 2 GiB; an asset holds at most 2 GiB"
        )));
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok((files, bytes))
}

fn write_asset(p: &Planned, path: &Path) -> anyhow::Result<()> {
    let out = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    match p.encoding {
        Encoding::Zstd => {
            let mut input =
                File::open(&p.source).with_context(|| format!("reading {}", p.source.display()))?;
            let mut enc = compression(p.bytes).encoder(BufWriter::new(out))?;
            std::io::copy(&mut input, &mut enc)
                .with_context(|| format!("compressing {}", p.source.display()))?;
            enc.finish()
                .context("finishing the zstd stream")?
                .flush()
                .context("flushing")?;
        }
        Encoding::TarZstd | Encoding::Tar => {
            let format = if p.encoding == Encoding::Tar {
                archive::Format::Tar
            } else {
                archive::Format::TarZst
            };
            let members = p
                .members
                .iter()
                .map(|(rel, source)| archive::Member {
                    name: PathBuf::from(rel),
                    source: source.clone(),
                })
                .collect();
            archive::write(
                BufWriter::new(out),
                format,
                members,
                archive::WriteOptions {
                    mtime: 0,
                    zstd: compression(p.bytes),
                },
                &|| false,
            )?
            .flush()
            .context("flushing")?;
        }
        other => anyhow::bail!("pack writes no {} asset", other.as_str()),
    }
    Ok(())
}

/// The published manifest. `host` and `entries` are as written. Each asset has
/// its planned files, with `checksum(i)` for the `i`th, and then its urls.
fn published<'c>(
    raw: &Map<String, Value>,
    plan: &[Planned],
    url_of: &dyn Fn(&str) -> String,
    checksum: impl Fn(usize) -> &'c str,
) -> anyhow::Result<String> {
    let mut assets: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for (i, p) in plan.iter().enumerate() {
        let mut v = Map::new();
        v.insert("url".to_owned(), Value::from(url_of(&p.file)));
        v.insert("checksum".to_owned(), Value::from(checksum(i)));
        v.insert("encoding".to_owned(), Value::from(p.encoding.as_str()));
        if p.executable {
            v.insert("executable".to_owned(), Value::Bool(true));
        }
        if let Some(platform) = &p.platform {
            v.insert("os".to_owned(), Value::from(platform.os.as_str()));
            v.insert("arch".to_owned(), Value::from(platform.arch.as_str()));
        }
        assets.entry(&p.asset).or_default().push(Value::Object(v));
    }
    // `plan` refused every url that cannot be published as written.
    let written = raw.get("assets").and_then(Value::as_object);
    for (name, variants) in written.into_iter().flatten() {
        let urls = variants.as_array().into_iter().flatten();
        let urls = urls.filter(|v| v.get("url").is_some_and(|url| !url.is_null()));
        assets.entry(name).or_default().extend(urls.cloned());
    }
    let mut top = Map::new();
    top.insert("manifest".to_owned(), Value::from(FORMAT_VERSION));
    for key in ["name", "version", "description", "host", "entries"] {
        if let Some(v) = raw.get(key) {
            top.insert(key.to_owned(), v.clone());
        }
    }
    top.insert("assets".to_owned(), serde_json::json!(assets));
    let mut text = serde_json::to_string_pretty(&Value::Object(top))
        .context("writing the published manifest")?;
    text.push('\n');
    Ok(text)
}

/// Parses the published manifest back as a `path:` manifest at `at`, and holds
/// it to the publisher's lists. Returns the warnings.
fn check_published(text: &str, at: &Path) -> anyhow::Result<Vec<String>> {
    let shown = at.display().to_string();
    let m = manifest::parse_manifest_bytes(text.as_bytes(), &shown, ManifestOrigin::Path)?;
    let warnings = m.check_publishable(Some(&ManifestBase::Path(at.to_path_buf())))?;
    Ok(warnings.iter().map(ToString::to_string).collect())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    use sha2::Digest as _;
    let mut f = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(buf.get(..n).unwrap_or_default());
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

#[cfg(test)]
mod tests;
