//! The plugin manifest, format 1: a pure parser.
//!
//! A manifest names the plugin (`name`, `version`), its default `host`, the
//! plugin path serving each component kind (`entries`, each on the default
//! host or its own) and the files it ships (`assets`, a map from name to
//! variants). This module reads one and checks everything that can be checked
//! from its bytes alone. It fetches nothing. The only host it knows is
//! `core.native`, which loads one library, so all its entries have to name the
//! same asset. The `requires` of that host has rules of its own too.
//!
//! The format version is read before anything else, so a newer format is
//! reported as that, not by what this heph cannot read in it. serde then
//! reads the rest into the types below. [`check_assets`] and
//! [`check_entries`] check what the types cannot express. What only the
//! platform decides (the variant, its encoding, its url) is checked at load,
//! for the variants it selects ([`Manifest::select_startup`],
//! [`Manifest::select_asset`]).
//!
//! A key this heph does not know is ignored at every level, whatever its
//! value: a later heph may add one, and the plugin still works on this one. So
//! a misspelled optional key (`encodng`) counts as left out. A manifest is
//! refused when a required key is missing or a known key has a wrong value.
//!
//! [`Manifest::skipped_entries`] names the keys ignored in `entries`, where an
//! unknown key is a component kind of a later heph. [`Manifest::skipped_keys`]
//! names those ignored everywhere else. Only `heph tool plugin pack`, which the
//! plugin's author runs, refuses them ([`Manifest::check_known_keys`]).
//!
//! A manifest from before heph's plugin protocol is refused as that, with the
//! plugin's name and version ([`ManifestError::built_before`]). Such a manifest
//! has no format version, or the `requires` of its `core.native` is a string.
//!
//! A url, as written or resolved, reaches no hash, and nothing here is keyed by
//! one. A parsed [`Manifest`] holds no base, so the same bytes resolve to other
//! urls against another base.
//!
//! # What is frozen
//!
//! Every heph reads the manifests that every other wrote, earlier and later:
//! - A format, once read, is read forever: format 1 has the fields of
//!   [`RawManifest`], [`HostRef`], [`OwnHostEntry`] and [`RawVariant`], and
//!   none of them gets another meaning (`format_1_is_read_forever`).
//! - A key that this heph does not know is passed over at every level
//!   (`unknown_keys_are_ignored`), in `entries` (`unknown_entry_kind_is_skipped`),
//!   in a `host` object (`unknown_host_keys_are_skipped`) and in the `requires`
//!   of [`CORE_NATIVE`] (`skips_unknown_requires_key`) too, so format 1 may gain
//!   one anywhere. What every heph understands in that `requires` is `protocol`
//!   and `needs` (`hplugin_abi::protocol::Requires`).
//! - An earlier heph says nothing about a later key, so a new key has to be one
//!   that it can do without. Anything it must not miss goes into `requires` or
//!   into a new format, for example a key without which it uses the wrong files.
//!   It answers a new format with "upgrade heph" (`manifest_version_read_first`).
//! - The text of a `description` or a `host.url` never gets a manifest refused.
//!   A value that is not a string does.

pub mod path;
pub mod url;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use hplugin::function::is_valid_name_segment;
use hplugin_abi::agree::{Entry as Pinned, PluginId};
pub use hplugin_runtime::parts::ComponentKind as EntryKind;
pub use path::{AssetKind, PathKindError, PluginPath, PluginPathError, is_asset_name};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde_json::Value as Json;
pub use url::{ManifestBase, ResolvedSource, check_url, resolve_url};

/// The manifest format this heph reads.
pub const FORMAT_VERSION: u64 = 1;
/// The largest manifest, in bytes, enforced while it streams.
pub const MAX_MANIFEST_BYTES: usize = 1 << 20;
/// The most assets one manifest lists.
pub const MAX_ASSETS: usize = 1000;
/// The engine's own host, the native loader. It is the one host name the parser
/// knows, because all entries on it have to name one library.
pub const CORE_NATIVE: &str = "core.native";
/// The longest description shown, in bytes; a longer one is cut.
const MAX_SHOWN_DESCRIPTION: usize = 200;
/// The operating systems `pack` and `check` accept, in Go's spelling.
pub const KNOWN_OS: &[&str] = &["darwin", "linux"];
/// The architectures `pack` and `check` accept, in Go's spelling.
pub const KNOWN_ARCH: &[&str] = &["amd64", "arm64"];

/// How the manifest was reached: a `local` asset is allowed only in a
/// manifest read from disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOrigin {
    /// Fetched by `url:`, pinned by its `.hephconfig` checksum.
    Url,
    /// Read from disk by `path:`. The `requires` of [`CORE_NATIVE`] may be left
    /// out: a load reads it from the plugin's library.
    Path,
    /// Read from disk by `pack`, which reads that `requires` as a load does.
    Pack,
}

/// A manifest refused, with the message to show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ManifestError {
    message: String,
    /// The plugin of a manifest from before the protocol.
    built_before: Option<Box<PluginId>>,
}

impl ManifestError {
    fn new(message: String) -> Self {
        Self {
            message,
            built_before: None,
        }
    }

    /// The manifest is from before heph's plugin protocol. No config file is
    /// known here. A caller that read the entry from one can say more, with
    /// [`Self::built_before`].
    fn before_protocol(id: PluginId, origin: ManifestOrigin) -> Self {
        let entry = match origin {
            ManifestOrigin::Url => Pinned::Given,
            ManifestOrigin::Path | ManifestOrigin::Pack => Pinned::Path,
        };
        Self {
            message: id.built_before_protocol(entry).message,
            built_before: Some(Box::new(id)),
        }
    }

    /// The plugin, if its manifest is from before heph's plugin protocol.
    pub fn built_before(&self) -> Option<&PluginId> {
        self.built_before.as_deref()
    }
}

/// A host an entry runs on: its name and what the plugin needs from it, in
/// the host's own format, compared as a JSON value (`1` is not `1.0`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HostRef {
    /// `<plugin>.<name>`, for a host that an entry of a known kind runs on.
    pub name: String,
    /// `null` where it is left out, which only a manifest from disk may do, and
    /// only for [`CORE_NATIVE`].
    #[serde(default)]
    pub requires: Json,
    /// Where the manifest of the host's plugin is, as written: advice for the
    /// user ([`Self::advised_url`]), which nothing fetches or compares.
    pub url: Option<String>,
}

impl HostRef {
    /// [`Self::url`] for a message, without userinfo or query. `None` for one
    /// that `heph tool plugin add` could not take: not an absolute url, or of a
    /// scheme that is not fetched.
    pub fn advised_url(&self) -> Option<String> {
        let url = check_url(self.url.as_deref()?).ok()??;
        Some(hcore::redact::redact_url(url.as_str()).into_owned())
    }
}

/// One `entries` value: the plugin path serving `kind`, on `host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    /// The host it runs on: the manifest's default for a plain path, its own
    /// otherwise.
    pub host: HostRef,
    pub path: PluginPath,
}

impl Entry {
    /// The file it names in `variant` of its asset, for a manifest at
    /// `manifest`. `None` unless the variant is `local`.
    pub(crate) fn local_file(&self, variant: &Variant, manifest: &Path) -> Option<PathBuf> {
        let VariantSource::Local { path } = &variant.source else {
            return None;
        };
        let mut file = url::resolve_local(path, manifest);
        file.extend(self.path.relpath());
        Some(file)
    }
}

/// The entries one host runs, for one `instantiate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntries<'m> {
    pub host: &'m HostRef,
    /// In kind order.
    pub entries: Vec<&'m Entry>,
}

impl HostEntries<'_> {
    /// [`HostRef::advised_url`] of the first of the entries that has one.
    pub fn advised_url(&self) -> Option<String> {
        self.entries.iter().find_map(|e| e.host.advised_url())
    }
}

/// A platform in Go's spelling (`linux/arm64`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}

impl Platform {
    pub fn new(os: impl Into<String>, arch: impl Into<String>) -> Self {
        Self {
            os: os.into(),
            arch: arch.into(),
        }
    }

    /// The platform of a Rust `target_os`/`target_arch` pair, in Go's
    /// spelling; an unsupported value passes through as written.
    pub fn from_rust(os: &str, arch: &str) -> Self {
        let os = match os {
            "macos" => "darwin",
            other => other,
        };
        let arch = match arch {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        Self::new(os, arch)
    }

    /// This heph's own platform.
    pub fn host() -> Self {
        Self::from_rust(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Whether this heph knows both the os and the arch.
    pub fn is_known(&self) -> bool {
        KNOWN_OS.contains(&self.os.as_str()) && KNOWN_ARCH.contains(&self.arch.as_str())
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.arch)
    }
}

/// How fetched bytes become files: the store's own enum, so the manifest and
/// the decoder cannot disagree on a spelling.
pub use hplugin_store::Encoding;

/// What `list`, `check` and `add` say of an `entries` key this heph skipped.
/// The key is the publisher's text, so it is quoted and escaped.
pub fn skipped_entry_text(key: &str) -> String {
    format!(
        "{}  a kind of component this heph does not know; upgrade heph to use it",
        quoted(key)
    )
}

/// How a host words a `requires` it refuses: the value itself for a number or
/// a string, the type otherwise (`the number 1`, `an array`).
pub fn describe_json(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(_) => "a boolean".to_owned(),
        Json::Number(n) => format!("the number {n}"),
        Json::String(s) => format!("the string {}", quoted(s)),
        Json::Array(_) => "an array".to_owned(),
        Json::Object(_) => "an object".to_owned(),
    }
}

/// The tail of the message for an entry path whose kind does not fit its
/// asset's: from the parser for an asset whose encoding says its kind, and
/// from the loader once a `local` asset is stat'd.
pub fn path_kind_message(kind: EntryKind, path: &PluginPath, err: PathKindError) -> String {
    let asset = path.asset();
    match err {
        PathKindError::ArchiveWithoutRelpath => format!(
            "entries.{kind} names {asset}, an archive asset; name a file inside it, \
             {asset}/<relpath>"
        ),
        PathKindError::RelpathOnFile => {
            format!("entries.{kind} names {path}, but {asset} is a file asset; name it {asset}")
        }
    }
}

/// A `sha256:` checksum of an asset's bytes as fetched.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct Sha256Checksum([u8; 32]);

impl Sha256Checksum {
    /// Parses `sha256:` followed by 64 lowercase hex digits, and nothing else.
    pub fn parse(s: &str) -> Option<Self> {
        let digits = s.strip_prefix("sha256:")?;
        let mut digest = [0u8; 32];
        hex::decode_to_slice(digits, &mut digest).ok()?;
        (!digits.bytes().any(|b| b.is_ascii_uppercase())).then_some(Self(digest))
    }

    /// The digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
    }
}

impl TryFrom<String> for Sha256Checksum {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        Self::parse(&s).ok_or_else(|| {
            format!(
                "{} is not sha256: followed by 64 lowercase hex digits",
                quoted(&s)
            )
        })
    }
}

impl fmt::Display for Sha256Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sha256:{}", hex::encode(self.0))
    }
}

impl fmt::Debug for Sha256Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Where one variant's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariantSource {
    /// Fetched (or, relative in a `path:` manifest, read beside it),
    /// checksummed, decoded and stored.
    Url {
        /// As written: absolute, or relative to the manifest.
        url: String,
        checksum: Sha256Checksum,
        /// As written; checked against [`Encoding`] only on the variant this
        /// platform selects.
        encoding: String,
        executable: bool,
    },
    /// A file or directory beside the manifest, used in place.
    Local { path: String },
}

/// One variant of an asset.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawVariant")]
pub struct Variant {
    /// `None` for the one variant serving every platform.
    pub platform: Option<Platform>,
    pub source: VariantSource,
}

/// A [`Variant`] as written.
#[derive(Deserialize)]
struct RawVariant {
    url: Option<String>,
    local: Option<String>,
    checksum: Option<Sha256Checksum>,
    #[serde(default, deserialize_with = "token")]
    os: Option<String>,
    #[serde(default, deserialize_with = "token")]
    arch: Option<String>,
    #[serde(default, deserialize_with = "token")]
    encoding: Option<String>,
    executable: Option<bool>,
}

/// An `os`, `arch` or `encoding`, which a later heph may know when this one
/// does not: only its spelling is checked.
fn token<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let s = String::deserialize(d)?;
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+');
    if s.is_empty() || !s.bytes().all(ok) {
        return Err(D::Error::custom(format!(
            "{} does not match [a-z0-9_+]+",
            quoted(&s)
        )));
    }
    Ok(Some(s))
}

impl TryFrom<RawVariant> for Variant {
    type Error = &'static str;

    fn try_from(raw: RawVariant) -> Result<Self, Self::Error> {
        let source = match (raw.url, raw.local) {
            (Some(url), None) => {
                let encoding = raw
                    .encoding
                    .unwrap_or_else(|| Encoding::Identity.as_str().to_owned());
                if raw.executable.is_some()
                    && Encoding::parse(&encoding).is_some_and(Encoding::is_archive)
                {
                    return Err(
                        "executable is for a file; an archive's entries carry their own modes",
                    );
                }
                VariantSource::Url {
                    url,
                    checksum: raw
                        .checksum
                        .ok_or("a url needs a checksum, sha256:<64 lowercase hex> of its bytes")?,
                    encoding,
                    executable: raw.executable.unwrap_or(false),
                }
            }
            (None, Some(path)) => {
                if raw.checksum.is_some() || raw.encoding.is_some() || raw.executable.is_some() {
                    return Err(
                        "a local asset is used in place, as it is: it takes no checksum, \
                         encoding or executable",
                    );
                }
                VariantSource::Local { path }
            }
            _ => return Err("a variant has exactly one of url and local"),
        };
        let platform = match (raw.os, raw.arch) {
            (None, None) => None,
            (Some(os), Some(arch)) => Some(Platform { os, arch }),
            _ => return Err("a platform variant states both os and arch"),
        };
        Ok(Self { platform, source })
    }
}

impl Variant {
    /// The encoding this heph knows the variant by, for a `url` variant.
    pub fn known_encoding(&self) -> Option<Encoding> {
        match &self.source {
            VariantSource::Url { encoding, .. } => Encoding::parse(encoding),
            VariantSource::Local { .. } => None,
        }
    }
}

/// One asset: its place in the namespace is its name (the map key).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<Variant>")]
pub struct Asset {
    /// One without a platform, or one per platform, sorted. Those with a known
    /// encoding are all files or all archives.
    variants: Vec<Variant>,
}

impl TryFrom<Vec<Variant>> for Asset {
    type Error = &'static str;

    fn try_from(mut variants: Vec<Variant>) -> Result<Self, Self::Error> {
        variants.sort_by(|a, b| a.platform.cmp(&b.platform));
        let platforms: BTreeSet<_> = variants.iter().map(|v| &v.platform).collect();
        if platforms.len() != variants.len()
            || variants.is_empty()
            || variants.len() > 1 && platforms.contains(&None)
        {
            return Err("an asset has one variant for every platform, or one per platform");
        }
        let kinds: BTreeSet<_> = variants
            .iter()
            .filter_map(Variant::known_encoding)
            .map(Encoding::is_archive)
            .collect();
        if kinds.len() > 1 {
            return Err("an asset's variants are all files or all archives");
        }
        Ok(Self { variants })
    }
}

impl Asset {
    /// Every variant, in platform order.
    pub fn variants(&self) -> impl Iterator<Item = &Variant> {
        self.variants.iter()
    }

    /// The variant `platform` takes: the platform-less one, or the one for
    /// exactly this platform. A platform this heph does not know selects no
    /// per-platform variant.
    pub fn select(&self, platform: &Platform) -> Option<&Variant> {
        self.variants().find(|v| match &v.platform {
            None => true,
            Some(p) => p == platform && platform.is_known(),
        })
    }

    /// Whether the asset is a file or a directory, from its known encodings,
    /// which are all of one kind. `None` for a `local` asset, whose kind only
    /// the filesystem has, and for an asset with no encoding that this heph
    /// knows.
    pub fn kind(&self) -> Option<AssetKind> {
        let encoding = self.variants().find_map(Variant::known_encoding)?;
        Some(if encoding.is_archive() {
            AssetKind::Archive
        } else {
            AssetKind::File
        })
    }
}

/// A parsed, checked manifest. It holds no base: urls are resolved per load
/// against the location `.hephconfig` pins, never cached with the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The manifest as messages name it.
    pub src: String,
    pub name: String,
    /// Informational only: messages and `list`, never hashed.
    pub version: String,
    /// What the plugin says it is, as written; messages show
    /// [`Manifest::shown_description`]. Never hashed.
    pub description: Option<String>,
    /// The default host, for entries written as plain paths.
    pub host: Option<HostRef>,
    /// In kind order, each kind once. Empty when this heph knows none of the
    /// plugin's kinds: it loads and provides nothing.
    pub entries: Vec<Entry>,
    /// The `entries` keys this heph does not know and skipped, sorted.
    pub skipped_entries: Vec<String>,
    /// Where each other key is that this heph does not know and ignored
    /// (`assets.src[0].path`), as read.
    pub skipped_keys: Vec<String>,
    pub assets: BTreeMap<String, Asset>,
}

/// The one field every format has.
#[derive(Deserialize)]
struct Format {
    manifest: Option<u64>,
}

/// A format 1 manifest as written.
#[derive(Deserialize)]
struct RawManifest {
    #[serde(rename = "manifest")]
    _format: u64,
    name: String,
    version: String,
    description: Option<String>,
    host: Option<HostRef>,
    /// Read by [`check_entries`], for the kinds this heph knows.
    entries: BTreeMap<String, Json>,
    assets: BTreeMap<String, Asset>,
}

/// An entry that is not a plain path.
#[derive(Deserialize)]
#[serde(expecting = "a plugin path, or an object with host and path")]
struct OwnHostEntry {
    host: HostRef,
    path: String,
}

/// One variant this platform selected, checked, with where to get it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected<'m> {
    pub name: &'m str,
    pub variant: &'m Variant,
    /// `None` for a `local` asset.
    pub encoding: Option<Encoding>,
    pub source: ResolvedSource,
}

impl Selected<'_> {
    /// `asset <name> (<url or path>)`, for messages.
    pub fn label(&self) -> String {
        self.source.label(self.name)
    }
}

/// A publisher warning from [`Manifest::check_publishable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishWarning {
    pub asset: String,
    message: String,
}

impl fmt::Display for PublishWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) use hmodel::plugin_path::thousands;

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.escape_default())
}

/// Reads one manifest from `reader`, at most [`MAX_MANIFEST_BYTES`] of it,
/// and checks it. `src` names the manifest in messages; `origin` says whether
/// it came by `url:` or `path:`.
pub fn parse_manifest(
    reader: impl Read,
    src: &str,
    origin: ManifestOrigin,
) -> Result<Manifest, ManifestError> {
    let mut bytes = Vec::new();
    // One byte past the cap tells an oversized manifest from one at the cap,
    // without reading the rest of it.
    reader
        .take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ManifestError::new(format!("reading plugin manifest {src}: {e}")))?;
    parse_manifest_bytes(&bytes, src, origin)
}

/// [`parse_manifest`] over bytes already in memory.
pub fn parse_manifest_bytes(
    bytes: &[u8],
    src: &str,
    origin: ManifestOrigin,
) -> Result<Manifest, ManifestError> {
    let mut skipped_keys = Vec::new();
    let raw =
        read_manifest(bytes, &mut skipped_keys).map_err(
            |detail| match released_before_protocol(bytes, src) {
                Some(id) => ManifestError::before_protocol(id, origin),
                None => ManifestError::new(format!("plugin manifest {src}: {detail}")),
            },
        )?;
    let mut manifest = Manifest {
        src: src.to_owned(),
        name: raw.name,
        version: raw.version,
        description: raw.description,
        host: raw.host,
        entries: Vec::new(),
        skipped_entries: Vec::new(),
        skipped_keys: Vec::new(),
        assets: raw.assets,
    };
    check_assets(&manifest.assets, origin).map_err(|e| manifest.err(e))?;
    let (entries, skipped) = check_entries(
        raw.entries,
        manifest.host.as_ref(),
        &manifest.assets,
        origin,
        &mut skipped_keys,
    )
    .map_err(|e| manifest.err(e))?;
    manifest.entries = entries;
    manifest.skipped_entries = skipped;
    manifest.skipped_keys = skipped_keys;
    // A plugin from before the plugin protocol has a version string here. `pack`
    // reads the right value from the library, and has its own message.
    let is_before = |e: &Entry| e.host.name == CORE_NATIVE && e.host.requires.is_string();
    if origin != ManifestOrigin::Pack && manifest.entries.iter().any(is_before) {
        return Err(ManifestError::before_protocol(manifest.id(), origin));
    }
    Ok(manifest)
}

/// The plugin of a manifest in the older form, which has no format version.
/// Releases with it stay pinned for good. Its name and its `artifacts` alone
/// identify the form, and nothing else in it is an error.
fn released_before_protocol(bytes: &[u8], src: &str) -> Option<PluginId> {
    #[derive(Deserialize)]
    struct Released {
        manifest: Option<Json>,
        name: String,
        version: Option<Json>,
        #[serde(rename = "artifacts")]
        _artifacts: Json,
    }
    let released: Released = serde_json::from_slice(bytes).ok()?;
    released.manifest.is_none().then(|| PluginId {
        name: released.name,
        version: released.version.and_then(|v| v.as_str().map(str::to_owned)),
        manifest: Some(src.to_owned()),
        ..PluginId::default()
    })
}

fn read_manifest(bytes: &[u8], skipped_keys: &mut Vec<String>) -> Result<RawManifest, String> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "over 1 MiB; a manifest holds at most {} bytes",
            thousands(MAX_MANIFEST_BYTES)
        ));
    }
    match read_json::<Format>(bytes, &mut Vec::new())?.manifest {
        Some(FORMAT_VERSION) => {}
        None => {
            return Err(format!(
                "no format version; a manifest states \"manifest\": {FORMAT_VERSION}"
            ));
        }
        Some(v) => {
            return Err(format!(
                "format {v}; this heph reads up to {FORMAT_VERSION}; upgrade heph"
            ));
        }
    }
    let raw: RawManifest = read_json(bytes, skipped_keys)?;
    crate::engine::engine::validate_plugin_name(&raw.name).map_err(|e| format!("{e:#}"))?;
    Ok(raw)
}

/// Reads one JSON document, as [`read_value`] does.
fn read_json<T: DeserializeOwned>(
    bytes: &[u8],
    skipped_keys: &mut Vec<String>,
) -> Result<T, String> {
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let value = read_value(&mut json, "", skipped_keys)?;
    json.end().map_err(|e| e.to_string())?;
    Ok(value)
}

/// Reads a `T`. An error says where in it (`assets.lib[0].os`), and
/// `skipped_keys` gains the path, below `at`, of each key that `T` does not
/// have.
fn read_value<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    from: D,
    at: &str,
    skipped_keys: &mut Vec<String>,
) -> Result<T, String> {
    let mut skip = |path: serde_ignored::Path<'_>| {
        let mut key = at.to_owned();
        push_path(&path, &mut key);
        skipped_keys.push(key);
    };
    serde_path_to_error::deserialize(serde_ignored::Deserializer::new(from, &mut skip))
        .map_err(|e| e.to_string())
}

/// Appends `path` to `out` in the form that `serde_path_to_error` has.
fn push_path(path: &serde_ignored::Path<'_>, out: &mut String) {
    use serde_ignored::Path;
    match path {
        Path::Root => {}
        Path::Seq { parent, index } => {
            push_path(parent, out);
            out.push_str(&format!("[{index}]"));
        }
        Path::Map { parent, key } => {
            push_path(parent, out);
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(key);
        }
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => push_path(parent, out),
    }
}

/// The assets' count and names, and what a `local` one may be.
fn check_assets(assets: &BTreeMap<String, Asset>, origin: ManifestOrigin) -> Result<(), String> {
    if assets.len() > MAX_ASSETS {
        return Err(format!(
            "{} assets; a manifest lists at most {}",
            thousands(assets.len()),
            thousands(MAX_ASSETS)
        ));
    }
    let mut relative = None;
    let mut any_local = false;
    for (name, asset) in assets {
        if !is_asset_name(name) {
            return Err(format!(
                "asset name {} is not valid; an asset name matches {} and holds at most {} bytes",
                quoted(name),
                path::ASSET_NAME_RULE,
                path::MAX_ASSET_NAME_BYTES
            ));
        }
        for variant in asset.variants() {
            let path = match &variant.source {
                VariantSource::Local { path } => path,
                VariantSource::Url { url, .. } => {
                    if matches!(check_url(url), Ok(None)) {
                        relative = Some(name);
                    }
                    continue;
                }
            };
            any_local = true;
            if !url::is_local_path(path) {
                return Err(format!(
                    "asset {name} local {} is not a path inside the manifest's directory",
                    quoted(path)
                ));
            }
        }
    }
    if any_local && origin == ManifestOrigin::Url {
        return Err(LOCAL_IN_URL_MANIFEST.to_owned());
    }
    if let Some(name) = relative
        && any_local
    {
        return Err(format!(
            "asset {name} has a relative url, but the manifest has local assets; name a file \
             beside the manifest with local, or write an absolute url"
        ));
    }
    Ok(())
}

const LOCAL_IN_URL_MANIFEST: &str = "a local asset, but the manifest was fetched from a URL; local \
                                     assets are for path: manifests only";

/// Every host has to have a `requires`. The exception is [`CORE_NATIVE`] in a
/// manifest read from disk, where the plugin's library says what it requires.
pub(super) fn check_requires(host: &HostRef, origin: ManifestOrigin) -> Result<(), String> {
    let native = host.name == CORE_NATIVE;
    if !host.requires.is_null() || native && origin != ManifestOrigin::Url {
        return Ok(());
    }
    let hint = if native {
        "; heph tool probe-native <library> prints the requires of a built library"
    } else {
        ""
    };
    Err(format!("host {} has no requires{hint}", host.name))
}

/// The entries of the kinds this heph knows, in kind order, and the keys of
/// the others.
fn check_entries(
    raw: BTreeMap<String, Json>,
    default: Option<&HostRef>,
    assets: &BTreeMap<String, Asset>,
    origin: ManifestOrigin,
    skipped_keys: &mut Vec<String>,
) -> Result<(Vec<Entry>, Vec<String>), String> {
    if raw.is_empty() {
        return Err("entries is empty; a plugin provides at least one kind".to_owned());
    }
    if let Some(default) = default {
        check_requires(default, origin)?;
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(raw.len());
    let mut skipped = Vec::new();
    let mut default_used = false;
    for (key, value) in raw {
        let Some(kind) = EntryKind::from_key(&key) else {
            skipped.push(key);
            continue;
        };
        let (host, path) = if let Json::String(path) = value {
            default_used = true;
            let host = default.cloned().ok_or_else(|| {
                format!(
                    "entries.{kind} is a plain path, but the manifest has no host; add a \
                     top-level host, or give the entry its own"
                )
            })?;
            (host, path)
        } else {
            let at = format!("entries.{kind}");
            let own: OwnHostEntry =
                read_value(value, &at, skipped_keys).map_err(|e| format!("{at}: {e}"))?;
            check_requires(&own.host, origin).map_err(|e| format!("{at}: {e}"))?;
            if default.is_some_and(|default| default.name == own.host.name) {
                return Err(format!(
                    "entries.{kind} names host {}, the manifest's default; write it as the plain \
                     path {}",
                    own.host.name,
                    quoted(&own.path)
                ));
            }
            (own.host, own.path)
        };
        // The host name of a skipped entry is not checked, because a later heph
        // may allow other names there.
        let mut segments = host.name.split('.');
        let (plugin, local) = (segments.next(), segments.next());
        let named = |segment: Option<&str>| segment.is_some_and(is_valid_name_segment);
        if !named(plugin) || !named(local) || segments.next().is_some() {
            return Err(format!(
                "entries.{kind} runs on host {}, which is not the name of a host; a host is \
                 <plugin>.<name>",
                quoted(&host.name)
            ));
        }
        let path = PluginPath::parse(&path).map_err(|e| {
            format!(
                "entries.{kind} names {}, which is not a plugin path: {e}",
                quoted(&path)
            )
        })?;
        let asset = assets.get(path.asset()).ok_or_else(|| {
            format!(
                "entries.{kind} names asset {}, which the manifest does not list",
                quoted(path.asset())
            )
        })?;
        if let Some(asset_kind) = asset.kind() {
            path.check_kind(asset_kind)
                .map_err(|e| path_kind_message(kind, &path, e))?;
        }
        entries.push(Entry { kind, host, path });
    }
    // A skipped entry may be the one that runs on the default host.
    if let Some(default) = default
        && !default_used
        && skipped.is_empty()
    {
        return Err(format!(
            "host {} runs no entry; remove it, or write an entry as a plain path",
            default.name
        ));
    }
    entries.sort_by_key(|e| e.kind);
    for (i, entry) in entries.iter().enumerate() {
        let Some(first) = entries
            .iter()
            .take(i)
            .find(|first| first.host.name == entry.host.name)
        else {
            continue;
        };
        if first.host.requires != entry.host.requires {
            return Err(format!(
                "entries.{} and entries.{} both run on {} with different requires, {} and {}; \
                 entries on one host state one requires",
                first.kind, entry.kind, entry.host.name, first.host.requires, entry.host.requires
            ));
        }
        if entry.host.name == CORE_NATIVE && first.path != entry.path {
            return Err(format!(
                "{CORE_NATIVE} loads one library; entries.{} names {} and entries.{} names {}",
                first.kind, first.path, entry.kind, entry.path
            ));
        }
    }
    Ok((entries, skipped))
}

impl Manifest {
    /// `detail` as an error, after the plugin and its manifest.
    pub(super) fn err(&self, detail: impl fmt::Display) -> ManifestError {
        ManifestError::new(format!(
            "plugin {} (manifest {}): {detail}",
            quoted(&self.name),
            self.src
        ))
    }

    /// The plugin as a refusal names it.
    pub(crate) fn id(&self) -> PluginId {
        PluginId {
            name: self.name.clone(),
            version: Some(self.version.clone()),
            manifest: Some(self.src.clone()),
            ..PluginId::default()
        }
    }

    /// The description on one line, with control characters escaped and a long
    /// one cut. `None` where there is nothing to show.
    pub fn shown_description(&self) -> Option<String> {
        let text = self.description.as_deref()?.trim();
        // `bound_text` leaves these two control characters as they are.
        let line = text.replace('\n', "\\n").replace('\t', "\\t");
        let shown = hcore::diagnostic::bound_text(&line, MAX_SHOWN_DESCRIPTION, &mut false);
        (!shown.is_empty()).then_some(shown)
    }

    /// Those of [`Self::skipped_keys`] that are in the manifest's `host`
    /// objects, each with the name of its host, sorted.
    pub fn skipped_host_keys(&self) -> BTreeSet<(&str, &str)> {
        let default = self.host.iter().map(|host| (host, "host.".to_owned()));
        let own =
            (self.entries.iter()).map(|e| (&e.host, format!("entries.{}.host.", e.kind.key())));
        (default.chain(own))
            .flat_map(|(host, at)| {
                let keys = self.skipped_keys.iter();
                keys.filter_map(move |key| Some((&*host.name, key.strip_prefix(&*at)?)))
            })
            .collect()
    }

    /// The start-up assets: the ones `entries` name, fetched at load.
    pub fn startup_assets(&self) -> BTreeSet<&str> {
        self.entries.iter().map(|e| e.path.asset()).collect()
    }

    /// The entries grouped by host, for one `instantiate` per host. Hosts are in
    /// bytewise name order, and each host's entries in kind order.
    pub fn hosts(&self) -> Vec<HostEntries<'_>> {
        let mut hosts: BTreeMap<&str, HostEntries<'_>> = BTreeMap::new();
        for entry in &self.entries {
            hosts
                .entry(&entry.host.name)
                .or_insert_with(|| HostEntries {
                    host: &entry.host,
                    entries: Vec::new(),
                })
                .entries
                .push(entry);
        }
        hosts.into_values().collect()
    }

    /// The start-up assets' variants for `platform`, in name order. Downloads
    /// nothing. It checks first that each asset has a variant, then that each
    /// variant's encoding is known and its url resolves against `base`.
    pub fn select_startup(
        &self,
        platform: &Platform,
        base: &ManifestBase,
    ) -> Result<Vec<Selected<'_>>, ManifestError> {
        let mut picked = Vec::new();
        for name in self.startup_assets() {
            let variant = self
                .assets
                .get(name)
                .and_then(|asset| asset.select(platform))
                .ok_or_else(|| {
                    ManifestError::new(format!(
                        "plugin {} {} (manifest {}) has no asset {name} for {platform}",
                        quoted(&self.name),
                        self.version,
                        self.src
                    ))
                })?;
            picked.push((name, variant));
        }
        picked
            .into_iter()
            .map(|(name, variant)| self.check_selected(name, variant, base))
            .collect()
    }

    /// The variant for `platform` of one asset that is fetched on first use. A
    /// plugin whose asset has no such variant still loads, so this fails at use.
    pub fn select_asset(
        &self,
        name: &str,
        platform: &Platform,
        base: &ManifestBase,
    ) -> Result<Selected<'_>, ManifestError> {
        let (name, asset) = self
            .assets
            .get_key_value(name)
            .ok_or_else(|| self.err(format!("no asset {} in it", quoted(name))))?;
        let variant = asset.select(platform).ok_or_else(|| {
            ManifestError::new(format!(
                "plugin {} has no asset {name} for {platform}",
                quoted(&self.name)
            ))
        })?;
        self.check_selected(name, variant, base)
    }

    /// The selected variant's encoding, then its url.
    fn check_selected<'m>(
        &'m self,
        name: &'m str,
        variant: &'m Variant,
        base: &ManifestBase,
    ) -> Result<Selected<'m>, ManifestError> {
        let (encoding, source) = match &variant.source {
            VariantSource::Url { url, encoding, .. } => {
                let known = Encoding::parse(encoding).ok_or_else(|| {
                    self.err(format!(
                        "asset {name} encoding {} is not known to this heph; upgrade heph",
                        quoted(encoding)
                    ))
                })?;
                let source = resolve_url(url, base)
                    .map_err(|e| self.err(format!("asset {name} url {e}")))?;
                (Some(known), source)
            }
            VariantSource::Local { path } => {
                let ManifestBase::Path(manifest) = base else {
                    return Err(self.err(LOCAL_IN_URL_MANIFEST));
                };
                let source = ResolvedSource::Local {
                    path: url::resolve_local(path, manifest),
                };
                (None, source)
            }
        };
        Ok(Selected {
            name,
            variant,
            encoding,
            source,
        })
    }

    /// A check that only `heph tool plugin pack` makes: this heph knows every
    /// `entries` kind and every other key. A loader ignores an unknown one.
    /// Without this check, a misspelled key ships a plugin that silently misses
    /// a component or a setting.
    pub fn check_known_keys(&self) -> Result<(), ManifestError> {
        if let Some(key) = self.skipped_entries.first() {
            let known: Vec<_> = EntryKind::ALL.iter().map(|kind| kind.key()).collect();
            return Err(self.err(format!(
                "entries key {} is not known to this heph; use one of {}, or a heph that knows it",
                quoted(key),
                known.join(", ")
            )));
        }
        if let Some(key) = self.skipped_keys.first() {
            return Err(self.err(format!(
                "key {} is not known to this heph, which ignores it at load; correct or remove \
                 it, or use a heph that knows it",
                quoted(key)
            )));
        }
        Ok(())
    }

    /// What `heph tool plugin pack` and `check` add to the parse. Every variant,
    /// not only this platform's, needs a known `os`/`arch`, a known encoding and
    /// a valid url. Given a base, the url has to resolve. Plain `http` is a
    /// warning.
    pub fn check_publishable(
        &self,
        base: Option<&ManifestBase>,
    ) -> Result<Vec<PublishWarning>, ManifestError> {
        let mut warnings = Vec::new();
        for (name, variant) in self
            .assets
            .iter()
            .flat_map(|(name, asset)| asset.variants().map(move |v| (name, v)))
        {
            let known = |field: &str, value: &str, known: &[&str]| {
                if known.contains(&value) {
                    return Ok(());
                }
                Err(self.err(format!(
                    "asset {name} {field} {} is not one heph publishes for; use {}",
                    quoted(value),
                    known.join(" or ")
                )))
            };
            if let Some(platform) = &variant.platform {
                known("os", &platform.os, KNOWN_OS)?;
                known("arch", &platform.arch, KNOWN_ARCH)?;
            }
            let VariantSource::Url { url, encoding, .. } = &variant.source else {
                continue;
            };
            known("encoding", encoding, &Encoding::ALL.map(|e| e.as_str()))?;
            let bad_url = |e| self.err(format!("asset {name} url {e}"));
            let absolute = check_url(url).map_err(bad_url)?;
            if let Some(base) = base {
                resolve_url(url, base).map_err(bad_url)?;
            }
            if let Some(url) = absolute
                && url.scheme() == "http"
            {
                warnings.push(PublishWarning {
                    asset: name.clone(),
                    message: format!(
                        "warning: {}",
                        self.err(format!(
                            "asset {name} url {} uses plain http; publish it over https",
                            quoted(&hcore::redact::redact_url(url.as_str()))
                        ))
                    ),
                });
            }
        }
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests;
