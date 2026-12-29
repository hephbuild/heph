//! The plugin manifest, format 1: a pure parser.
//!
//! A manifest names the plugin (`name`, `version`), its default `host`, the
//! plugin path serving each component kind (`entries`, each on the default
//! host or its own) and the files it ships (`assets`, a map from name to
//! variants). This module reads one and checks everything that can be checked
//! from its bytes alone; it fetches nothing and knows no host but
//! `core.native`, and that only for the one-library rule (D25).
//!
//! A manifest wrong in two ways reports the earlier of these checks:
//!
//! 1. Format version, read before anything else, so a newer format is never
//!    reported as an unknown field ([`parse_manifest`]).
//! 2. Strict parse: JSON types, unknown fields, duplicate keys, and each
//!    variant's own fields (their combinations, `checksum`, `os`/`arch` and
//!    `encoding` spellings).
//! 3. Names: the plugin's, then the assets' (and their count); then each
//!    asset's variant set (one platform-less variant or one per platform, one
//!    kind), `local` only in a `path:` manifest, never beside `url`, and
//!    staying inside the manifest's directory.
//! 4. Entry forms: `entries` not empty, a default host for a plain path, no
//!    object naming the default host, no unused default host.
//! 5. `requires` agreement among the entries on one host.
//! 6. Entry paths against the assets, and one library for `core.native`.
//!
//! A manifest from before heph's plugin protocol is refused as that, and with
//! the plugin's name and version ([`ManifestError::built_before`]): one
//! without a format version, at step 1, and one whose `core.native`
//! `requires` is a version string, after the rest.
//!
//! An `entries` key this heph does not know is skipped, not refused: a later
//! heph may add a component kind, and the rest of the plugin still works on
//! this one. Its value is not looked at, since a later kind may take any
//! form. [`Manifest::skipped_entries`] names what was skipped.
//!
//! 7. At load, per variant this platform selects ([`Manifest::select_startup`],
//!    [`Manifest::select_asset`]): the platform, the encoding, then the url.
//!
//! A url, as written or resolved, reaches no hash: nothing here is keyed by
//! one, and a parsed [`Manifest`] holds no base, so resolving against another
//! base gives other urls from the same bytes (I24).
//!
//! # What is frozen
//!
//! Every heph reads the manifests that every other wrote, earlier and later:
//! - A format, once read, is read forever: format 1 has the fields of
//!   `TOP_FIELDS`, `HOST_FIELDS`, `ENTRY_FIELDS` and `VARIANT_FIELDS`, and none
//!   of them gets another meaning (`format_1_is_read_forever`).
//! - A key that this heph does not know is passed over in `entries`
//!   (`unknown_entry_kind_is_skipped`) and in the `requires` of [`CORE_NATIVE`]
//!   (`skips_unknown_requires_key`), so either may gain one. What every heph
//!   understands in that `requires` is `protocol` and `needs`
//!   (`hplugin_abi::protocol::Requires`).
//! - A new field anywhere else is a new format, which an earlier heph answers
//!   with "upgrade heph" (`manifest_version_read_first`). Passed over, it could
//!   have the wrong files used without a word.

mod json;
pub mod path;
pub mod url;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;

use hplugin_abi::agree::{Entry as Pinned, PluginId};
use json::Json;
pub use path::{AssetKind, PathKindError, PluginPath, PluginPathError, is_asset_name};
pub use url::{
    AssetUrl, LocalPathError, ManifestBase, ResolvedSource, UrlError, UrlForm, check_url,
    classify_url, redact_url, resolve_url,
};

/// The manifest format this heph reads.
pub const FORMAT_VERSION: u64 = 1;
/// The largest manifest, in bytes, enforced while it streams.
pub const MAX_MANIFEST_BYTES: usize = 1 << 20;
/// The most assets one manifest lists.
pub const MAX_ASSETS: usize = 1000;
/// The engine's own host, the native loader: the one host name the parser
/// knows, for the one-library rule (D25).
pub const CORE_NATIVE: &str = "core.native";
/// The operating systems `pack` and `check` accept, in Go's spelling.
pub const KNOWN_OS: &[&str] = &["darwin", "linux"];
/// The architectures `pack` and `check` accept, in Go's spelling.
pub const KNOWN_ARCH: &[&str] = &["amd64", "arm64"];

const TOP_FIELDS: &[&str] = &["manifest", "name", "version", "host", "entries", "assets"];
const HOST_FIELDS: &[&str] = &["name", "requires"];
const ENTRY_FIELDS: &[&str] = &["host", "path"];
const VARIANT_FIELDS: &[&str] = &[
    "url",
    "local",
    "checksum",
    "os",
    "arch",
    "encoding",
    "executable",
];
const HOST_HINT: &str = "a host object holds exactly name and requires";
const ENTRY_HINT: &str = "an entry object holds exactly host and path";

/// How the manifest was reached: a `local` asset is allowed only in a
/// manifest read through `path:` (I19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOrigin {
    /// Fetched by `url:`, pinned by its `.hephconfig` checksum.
    Url,
    /// Read from disk by `path:`.
    Path,
    /// Read from disk by `pack`, which fills in the `requires` of
    /// [`CORE_NATIVE`] where it is left out.
    Pack,
}

/// What went wrong, for a caller that acts on it; the message says the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManifestErrorKind {
    /// The manifest could not be read.
    Read,
    /// The manifest is over [`MAX_MANIFEST_BYTES`].
    TooLarge,
    /// The manifest is not one JSON document.
    Json,
    /// Written before heph's plugin protocol: see
    /// [`ManifestError::built_before`].
    BuiltBeforeProtocol,
    /// No `manifest` field, and no manifest from before the protocol either.
    NoFormatVersion,
    /// A format newer than this heph reads: upgrade heph.
    FormatTooNew,
    /// A `manifest` field that is not a format number.
    BadFormatVersion,
    /// A wrong JSON type, an unknown or missing field, a duplicate key, or a
    /// variant field spelled or combined wrong.
    Shape,
    /// The plugin's name is invalid or reserved.
    Name,
    /// An asset name outside the grammar.
    AssetName,
    /// More than [`MAX_ASSETS`] assets.
    AssetCount,
    /// An asset's variant set breaks the variant rules.
    Variants,
    /// A `local` asset in a manifest fetched by `url:`.
    LocalInUrlManifest,
    /// `url` and `local` assets in one manifest.
    MixedSources,
    /// A `local` path that leaves the manifest's directory, or is malformed.
    LocalPath,
    /// `entries` empty, or an entry's host form wrong.
    EntryForm,
    /// Two entries on one host with different `requires`.
    RequiresConflict,
    /// An entry path that is malformed or does not fit its asset.
    EntryPath,
    /// `core.native` entries naming more than one file.
    NativeLibraries,
    /// No variant of an asset for this platform.
    MissingVariant,
    /// No asset of that name.
    UnknownAsset,
    /// An encoding this heph does not know: upgrade heph.
    UnknownEncoding,
    /// A url that is malformed, or does not resolve.
    Url,
    /// A url scheme this heph does not fetch: upgrade heph.
    UnknownScheme,
    /// A value `pack` and `check` refuse that a loader would skip.
    Publish,
}

/// A manifest refused, with the message to show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ManifestError {
    kind: ManifestErrorKind,
    message: String,
    /// The plugin of a manifest from before the protocol.
    built_before: Option<Box<PluginId>>,
}

impl ManifestError {
    fn new(kind: ManifestErrorKind, message: String) -> Self {
        Self {
            kind,
            message,
            built_before: None,
        }
    }

    /// The manifest is from before heph's plugin protocol. No config file is
    /// known here; who read it from one says more ([`Self::built_before`]).
    fn before_protocol(id: PluginId, origin: ManifestOrigin) -> Self {
        let entry = match origin {
            ManifestOrigin::Url => Pinned::Given,
            ManifestOrigin::Path | ManifestOrigin::Pack => Pinned::Path,
        };
        Self {
            kind: ManifestErrorKind::BuiltBeforeProtocol,
            message: id.built_before_protocol(entry).message,
            built_before: Some(Box::new(id)),
        }
    }

    /// What went wrong.
    pub fn kind(&self) -> ManifestErrorKind {
        self.kind
    }

    /// The plugin, if its manifest is from before heph's plugin protocol.
    pub fn built_before(&self) -> Option<&PluginId> {
        self.built_before.as_deref()
    }

    /// Whether the fix is a newer heph.
    pub fn is_upgrade(&self) -> bool {
        matches!(
            self.kind,
            ManifestErrorKind::FormatTooNew
                | ManifestErrorKind::UnknownEncoding
                | ManifestErrorKind::UnknownScheme
        )
    }
}

/// A component kind an entry serves, in kind order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    Providers,
    Drivers,
    Functions,
    Hooks,
    Runners,
    /// Credential presenters.
    Presenters,
    /// Credential source kinds.
    Sources,
    /// Remote cache backends.
    CacheBackends,
}

impl EntryKind {
    /// Every kind, in kind order.
    pub const ALL: [Self; 8] = [
        Self::Providers,
        Self::Drivers,
        Self::Functions,
        Self::Hooks,
        Self::Runners,
        Self::Presenters,
        Self::Sources,
        Self::CacheBackends,
    ];

    /// The `entries` key.
    pub fn key(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Drivers => "drivers",
            Self::Functions => "functions",
            Self::Hooks => "hooks",
            Self::Runners => "runners",
            Self::Presenters => "presenters",
            Self::Sources => "sources",
            Self::CacheBackends => "cache_backends",
        }
    }

    /// The kind an `entries` key names, if this heph knows it.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }
}

impl fmt::Display for EntryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// A host an entry runs on: its name and what the plugin needs from it, in
/// the host's own format, compared as a JSON value (`1` is not `1.0`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostRef {
    pub name: String,
    /// `null` where [`ManifestOrigin::Pack`] lets it be left out.
    pub requires: serde_json::Value,
}

/// One `entries` value: the plugin path serving `kind`, on `host`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry {
    pub kind: EntryKind,
    /// The host it runs on: the manifest's default for a plain path, its own
    /// otherwise.
    pub host: HostRef,
    /// Whether the entry names its own host (the object form).
    pub own_host: bool,
    pub path: PluginPath,
}

/// The entries one host runs, for one `instantiate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntries<'m> {
    pub host: &'m HostRef,
    /// In kind order.
    pub entries: Vec<&'m Entry>,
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

/// How a message names a JSON value's type, as the parser's own messages do:
/// the value itself for a number or a string, the type otherwise (`the number
/// 1`, `an array`). For hosts wording a `requires` they refuse.
pub fn describe_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(_) => "a boolean".to_owned(),
        serde_json::Value::Number(n) => format!("the number {n}"),
        serde_json::Value::String(s) => format!("the string \"{}\"", s.escape_default()),
        serde_json::Value::Array(_) => "an array".to_owned(),
        serde_json::Value::Object(_) => "an object".to_owned(),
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

/// The encoding a variant that names none uses.
pub const DEFAULT_ENCODING: Encoding = Encoding::Identity;

/// A file encoding gives the file `<name>`, an archive the directory
/// `<name>/`.
pub fn encoding_kind(encoding: Encoding) -> AssetKind {
    if encoding.is_archive() {
        AssetKind::Archive
    } else {
        AssetKind::File
    }
}

/// A `sha256:` checksum of an asset's bytes as fetched.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Checksum([u8; 32]);

impl Sha256Checksum {
    /// Parses `sha256:` followed by 64 lowercase hex digits, and nothing else.
    pub fn parse(s: &str) -> Option<Self> {
        let hex_digits = s.strip_prefix("sha256:")?;
        if hex_digits.len() != 64
            || !hex_digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let mut digest = [0u8; 32];
        hex::decode_to_slice(hex_digits, &mut digest).ok()?;
        Some(Self(digest))
    }

    /// The digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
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
#[non_exhaustive]
pub enum VariantSource {
    /// Fetched (or, relative in a `path:` manifest, read beside it),
    /// checksummed, decoded and stored.
    Url {
        /// As written: absolute, or relative to the manifest.
        url: String,
        checksum: Sha256Checksum,
        /// As written, an opaque `[a-z0-9_+]+`; checked against
        /// [`Encoding`] only on the variant this platform selects.
        encoding: String,
        executable: bool,
    },
    /// A file or directory beside the manifest, used in place.
    Local { path: String },
}

/// One variant of an asset.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Variant {
    /// `None` for the one variant serving every platform.
    pub platform: Option<Platform>,
    pub source: VariantSource,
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

/// An asset's variants: one for every platform, or one per platform.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Variants {
    All(Variant),
    /// Sorted by platform, each platform once.
    PerPlatform(Vec<Variant>),
}

/// One asset: its place in the namespace is its name (the map key).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Asset {
    pub variants: Variants,
}

impl Asset {
    /// Every variant, in platform order.
    pub fn variants(&self) -> impl Iterator<Item = &Variant> {
        let (all, per): (Option<&Variant>, &[Variant]) = match &self.variants {
            Variants::All(v) => (Some(v), &[]),
            Variants::PerPlatform(vs) => (None, vs),
        };
        all.into_iter().chain(per)
    }

    /// The variant `platform` takes: the platform-less one, or the one for
    /// exactly this platform. A platform this heph does not know selects no
    /// per-platform variant.
    pub fn select(&self, platform: &Platform) -> Option<&Variant> {
        match &self.variants {
            Variants::All(v) => Some(v),
            Variants::PerPlatform(vs) if platform.is_known() => {
                vs.iter().find(|v| v.platform.as_ref() == Some(platform))
            }
            Variants::PerPlatform(_) => None,
        }
    }

    /// Whether the asset is a file or a directory, when its manifest says:
    /// from its known encodings (all the same kind, D40). `None` for a
    /// `local` asset, whose kind is the filesystem's, and for an asset whose
    /// every encoding is unknown to this heph.
    pub fn kind(&self) -> Option<AssetKind> {
        self.variants()
            .find_map(Variant::known_encoding)
            .map(encoding_kind)
    }
}

/// A parsed, checked manifest. It holds no base: urls are resolved per load
/// against the location `.hephconfig` pins, never cached with the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Manifest {
    /// The manifest as messages name it.
    pub src: String,
    pub name: String,
    /// Informational only: messages and `list`, never hashed.
    pub version: String,
    /// The default host, for entries written as plain paths.
    pub host: Option<HostRef>,
    /// In kind order, each kind once. Empty when this heph knows none of the
    /// plugin's kinds: it loads and provides nothing.
    pub entries: Vec<Entry>,
    /// The `entries` keys this heph does not know and skipped, sorted.
    pub skipped_entries: Vec<String>,
    pub assets: BTreeMap<String, Asset>,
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
    /// `asset <name> (<as written> → <resolved>)`, for messages.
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

/// An object key in a JSON path: bare when plain, quoted and escaped
/// otherwise.
fn key_label(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
    {
        key.to_owned()
    } else {
        format!("\"{}\"", key.escape_default())
    }
}

/// `[a-z0-9_+]+`: the opaque spelling of `os`, `arch` and `encoding`.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+'))
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.escape_default())
}

/// Builds messages with the manifest's prefix: `plugin manifest <src>` until
/// the plugin's name is read, `plugin "x" (manifest <src>)` after.
struct Ctx<'a> {
    src: &'a str,
    name: Option<&'a str>,
    /// Whether [`CORE_NATIVE`] may leave out its `requires`.
    pack: bool,
}

impl Ctx<'_> {
    fn prefix(&self) -> String {
        match self.name {
            Some(name) => format!("plugin {} (manifest {})", quoted(name), self.src),
            None => format!("plugin manifest {}", self.src),
        }
    }

    /// `<prefix>: <detail>`.
    fn err(&self, kind: ManifestErrorKind, detail: impl fmt::Display) -> ManifestError {
        ManifestError::new(kind, format!("{}: {detail}", self.prefix()))
    }

    /// `<prefix> <detail>`, for a detail that reads on from the plugin.
    fn err_has(&self, kind: ManifestErrorKind, detail: impl fmt::Display) -> ManifestError {
        ManifestError::new(kind, format!("{} {detail}", self.prefix()))
    }

    /// Refuses a key given twice, then a key outside `allowed`, in an object
    /// at `path` (`""` for the top level).
    fn check_fields(
        &self,
        path: &str,
        members: &[(String, Json)],
        allowed: &[&str],
        hint: &str,
    ) -> Result<(), ManifestError> {
        let at = |detail: String| {
            if path.is_empty() {
                self.err_has(ManifestErrorKind::Shape, detail)
            } else {
                self.err(ManifestErrorKind::Shape, format!("{path} {detail}"))
            }
        };
        if let Some(key) = json::duplicate_key(members) {
            return Err(at(format!("has field {} twice", quoted(key))));
        }
        if let Some((key, _)) = members.iter().find(|(k, _)| !allowed.contains(&k.as_str())) {
            return Err(at(format!("has unknown field {}; {hint}", quoted(key))));
        }
        Ok(())
    }

    /// A string field, or a type error naming `path`.
    fn string(&self, path: &str, value: &Json, what: &str) -> Result<String, ManifestError> {
        match value {
            Json::String(s) => Ok(s.clone()),
            other => Err(self.err(
                ManifestErrorKind::Shape,
                format!("{path} is {}; {what}", other.describe()),
            )),
        }
    }
}

fn get<'j>(members: &'j [(String, Json)], key: &str) -> Option<&'j Json> {
    members.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Reads one manifest from `reader`, at most [`MAX_MANIFEST_BYTES`] of it,
/// and checks it (steps 1–6). `src` names the manifest in messages; `origin`
/// says whether it came by `url:` or `path:`.
pub fn parse_manifest(
    reader: impl Read,
    src: &str,
    origin: ManifestOrigin,
) -> Result<Manifest, ManifestError> {
    let mut bytes = Vec::new();
    // One byte past the cap tells an oversized manifest from one at the cap,
    // without reading the rest of it.
    let limit = u64::try_from(MAX_MANIFEST_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    reader.take(limit).read_to_end(&mut bytes).map_err(|e| {
        ManifestError::new(
            ManifestErrorKind::Read,
            format!("reading plugin manifest {src}: {e}"),
        )
    })?;
    parse_manifest_bytes(&bytes, src, origin)
}

/// [`parse_manifest`] over bytes already in memory.
pub fn parse_manifest_bytes(
    bytes: &[u8],
    src: &str,
    origin: ManifestOrigin,
) -> Result<Manifest, ManifestError> {
    let pack = origin == ManifestOrigin::Pack;
    let unnamed = Ctx {
        src,
        name: None,
        pack,
    };
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(unnamed.err_has(
            ManifestErrorKind::TooLarge,
            format!(
                "is over 1 MiB; a manifest holds at most {} bytes",
                thousands(MAX_MANIFEST_BYTES)
            ),
        ));
    }
    let doc = json::parse(bytes)
        .map_err(|e| unnamed.err_has(ManifestErrorKind::Json, format!("is not valid JSON: {e}")))?;
    let Json::Object(top) = doc else {
        return Err(unnamed.err_has(
            ManifestErrorKind::Json,
            format!("is {}; a manifest is a JSON object", doc.describe()),
        ));
    };

    // 1. The format version, before any other field is looked at.
    if let Some(id) = released_before_protocol(&top, src) {
        return Err(ManifestError::before_protocol(id, origin));
    }
    read_format_version(&top, &unnamed)?;

    // 2. Strict parse. A repeated top-level key is refused before the name
    // is read, since `name` itself may be the repeated one.
    if let Some(key) = json::duplicate_key(&top) {
        return Err(unnamed.err_has(
            ManifestErrorKind::Shape,
            format!("has field {} twice", quoted(key)),
        ));
    }
    let name = match get(&top, "name") {
        None => {
            return Err(unnamed.err_has(
                ManifestErrorKind::Shape,
                "has no name; a manifest names its plugin",
            ));
        }
        Some(v) => unnamed.string("name", v, "a name is a string")?,
    };
    let ctx = Ctx {
        src,
        name: Some(&name),
        pack,
    };
    // Unknown fields, once the message can name the plugin.
    if let Some((key, _)) = top.iter().find(|(k, _)| !TOP_FIELDS.contains(&k.as_str())) {
        return Err(ctx.err_has(
            ManifestErrorKind::Shape,
            format!(
                "has unknown field {}; a format 1 manifest holds manifest, name, version, host, \
                 entries and assets",
                quoted(key)
            ),
        ));
    }
    let version = match get(&top, "version") {
        None => {
            return Err(ctx.err_has(
                ManifestErrorKind::Shape,
                "has no version; a manifest states its plugin's version",
            ));
        }
        Some(v) => ctx.string("version", v, "a version is a string")?,
    };
    let host = get(&top, "host")
        .map(|h| parse_host(&ctx, "host", h))
        .transpose()?;
    let (raw_entries, skipped_entries) = match get(&top, "entries") {
        None => {
            return Err(ctx.err_has(
                ManifestErrorKind::Shape,
                "has no entries; a plugin provides at least one kind",
            ));
        }
        Some(e) => parse_entries(&ctx, e)?,
    };
    let raw_assets = match get(&top, "assets") {
        None => {
            return Err(ctx.err_has(
                ManifestErrorKind::Shape,
                "has no assets; a manifest lists the files its entries name",
            ));
        }
        Some(a) => parse_assets(&ctx, a)?,
    };

    // 3. Names, then the assets' variant sets and sources.
    if let Err(e) = crate::engine::engine::validate_plugin_name(&name) {
        return Err(unnamed.err(ManifestErrorKind::Name, format!("{e:#}")));
    }
    let assets = check_assets(&ctx, raw_assets, origin)?;

    // 4–6. Entries.
    let entries = check_entries(&ctx, host.as_ref(), raw_entries, &skipped_entries, &assets)?;

    // Heph's plugin interface once had a version instead of the protocol.
    // `pack` reads what to write from the library, and says so itself.
    let is_before = |e: &Entry| e.host.name == CORE_NATIVE && e.host.requires.is_string();
    if !pack && entries.iter().any(is_before) {
        let id = plugin_id(&name, Some(&version), src);
        return Err(ManifestError::before_protocol(id, origin));
    }

    Ok(Manifest {
        src: src.to_owned(),
        name,
        version,
        host,
        entries,
        skipped_entries,
        assets,
    })
}

fn plugin_id(name: &str, version: Option<&str>, src: &str) -> PluginId {
    PluginId {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        manifest: Some(src.to_owned()),
        library: None,
    }
}

/// The plugin of a manifest in the form that heph released before the one with
/// a format version: `{"name", "version", "artifacts": [..]}`. Releases with
/// it stay pinned for good, so it is told by its name and its `artifacts`
/// alone, and nothing else in it is an error.
fn released_before_protocol(top: &[(String, Json)], src: &str) -> Option<PluginId> {
    if get(top, "manifest").is_some() || get(top, "artifacts").is_none() {
        return None;
    }
    let text = |key| match get(top, key) {
        Some(Json::String(text)) => Some(text.as_str()),
        _ => None,
    };
    Some(plugin_id(text("name")?, text("version"), src))
}

fn read_format_version(top: &[(String, Json)], ctx: &Ctx<'_>) -> Result<(), ManifestError> {
    let mut versions = top.iter().filter(|(k, _)| k == "manifest").map(|(_, v)| v);
    let (Some(version), None) = (versions.next(), versions.next()) else {
        return Err(if top.iter().any(|(k, _)| k == "manifest") {
            ctx.err_has(
                ManifestErrorKind::BadFormatVersion,
                "has field \"manifest\" twice",
            )
        } else {
            ctx.err_has(
                ManifestErrorKind::NoFormatVersion,
                format!("has no format version; a manifest states \"manifest\": {FORMAT_VERSION}"),
            )
        });
    };
    match version {
        Json::Number(n) => match n.as_u64() {
            Some(FORMAT_VERSION) => Ok(()),
            Some(v) if v > FORMAT_VERSION => Err(ctx.err_has(
                ManifestErrorKind::FormatTooNew,
                format!("is format {v}; this heph reads up to {FORMAT_VERSION}; upgrade heph"),
            )),
            _ => Err(ctx.err_has(
                ManifestErrorKind::BadFormatVersion,
                format!(
                    "has format version {n}; a format version is a whole number, \
                     {FORMAT_VERSION} for this heph"
                ),
            )),
        },
        other => Err(ctx.err(
            ManifestErrorKind::BadFormatVersion,
            format!(
                "manifest is {}; the format version is a number, {FORMAT_VERSION}",
                other.describe()
            ),
        )),
    }
}

fn parse_host(ctx: &Ctx<'_>, path: &str, value: &Json) -> Result<HostRef, ManifestError> {
    let Json::Object(members) = value else {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!(
                "{path} is {}; a host is an object with name and requires",
                value.describe()
            ),
        ));
    };
    ctx.check_fields(path, members, HOST_FIELDS, HOST_HINT)?;
    let missing = |field: &str| {
        ctx.err(
            ManifestErrorKind::Shape,
            format!("{path} has no {field}; {HOST_HINT}"),
        )
    };
    let name = get(members, "name").ok_or_else(|| missing("name"))?;
    let filled_in = ctx.pack && matches!(name, Json::String(name) if name == CORE_NATIVE);
    let requires = match get(members, "requires") {
        Some(requires) => requires,
        None if filled_in => &Json::Null,
        None if matches!(name, Json::String(name) if name == CORE_NATIVE) => {
            return Err(ctx.err(
                ManifestErrorKind::Shape,
                format!(
                    "{path} has no requires; {HOST_HINT}. heph tool probe-native <library> prints \
                     the requires of a built library"
                ),
            ));
        }
        None => return Err(missing("requires")),
    };
    let name = ctx.string(&format!("{path}.name"), name, "a host name is a string")?;
    if let Some((at, key)) = requires.first_duplicate() {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!("{path}.requires{at} has field {} twice", quoted(key)),
        ));
    }
    Ok(HostRef {
        name,
        requires: requires.clone().into_value(),
    })
}

/// What `list`, `check` and `add` say of an `entries` key this heph skipped.
/// The key is the publisher's text, so it is quoted and escaped.
pub fn skipped_entry_text(key: &str) -> String {
    format!(
        "{}  a kind of component this heph does not know; upgrade heph to use it",
        quoted(key)
    )
}

/// An `entries` value before its paths and hosts are checked.
enum RawEntry {
    Plain(String),
    Own { host: HostRef, path: String },
}

/// The entries of kinds this heph knows, and the keys of those it does not,
/// sorted.
type ParsedEntries = (Vec<(EntryKind, RawEntry)>, Vec<String>);

fn parse_entries(ctx: &Ctx<'_>, value: &Json) -> Result<ParsedEntries, ManifestError> {
    let Json::Object(members) = value else {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!(
                "entries is {}; entries maps component kinds to plugin paths",
                value.describe()
            ),
        ));
    };
    if let Some(key) = json::duplicate_key(members) {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!("entries lists {} twice", quoted(key)),
        ));
    }
    let mut entries = Vec::with_capacity(members.len());
    let mut skipped = Vec::new();
    for (key, value) in members {
        let Some(kind) = EntryKind::from_key(key) else {
            skipped.push(key.clone());
            continue;
        };
        let path = format!("entries.{key}");
        let raw = match value {
            Json::String(s) => RawEntry::Plain(s.clone()),
            Json::Object(fields) => {
                ctx.check_fields(&path, fields, ENTRY_FIELDS, ENTRY_HINT)?;
                let missing = |field: &str| {
                    ctx.err(
                        ManifestErrorKind::Shape,
                        format!("{path} has no {field}; {ENTRY_HINT}"),
                    )
                };
                let host = get(fields, "host").ok_or_else(|| missing("host"))?;
                let entry_path = get(fields, "path").ok_or_else(|| missing("path"))?;
                RawEntry::Own {
                    host: parse_host(ctx, &format!("{path}.host"), host)?,
                    path: ctx.string(
                        &format!("{path}.path"),
                        entry_path,
                        "a path is a plugin path string",
                    )?,
                }
            }
            other => {
                return Err(ctx.err(
                    ManifestErrorKind::Shape,
                    format!(
                        "{path} is {}; an entry is a plugin path string or an object with host \
                         and path",
                        other.describe()
                    ),
                ));
            }
        };
        entries.push((kind, raw));
    }
    entries.sort_by_key(|(kind, _)| *kind);
    skipped.sort_unstable();
    Ok((entries, skipped))
}

fn parse_assets(ctx: &Ctx<'_>, value: &Json) -> Result<Vec<(String, Vec<Variant>)>, ManifestError> {
    let Json::Object(members) = value else {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!(
                "assets is {}; assets maps asset names to their variants",
                value.describe()
            ),
        ));
    };
    if let Some(key) = json::duplicate_key(members) {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!("assets lists {} twice", quoted(key)),
        ));
    }
    members
        .iter()
        .map(|(name, value)| {
            let path = format!("assets.{}", key_label(name));
            let Json::Array(items) = value else {
                return Err(ctx.err(
                    ManifestErrorKind::Shape,
                    format!(
                        "{path} is {}; an asset is a list of variants",
                        value.describe()
                    ),
                ));
            };
            let variants = items
                .iter()
                .enumerate()
                .map(|(i, item)| parse_variant(ctx, &format!("{path}[{i}]"), item))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((name.clone(), variants))
        })
        .collect()
}

fn parse_variant(ctx: &Ctx<'_>, path: &str, value: &Json) -> Result<Variant, ManifestError> {
    let Json::Object(members) = value else {
        return Err(ctx.err(
            ManifestErrorKind::Shape,
            format!("{path} is {}; a variant is an object", value.describe()),
        ));
    };
    ctx.check_fields(
        path,
        members,
        VARIANT_FIELDS,
        "a variant holds url or local, checksum, os, arch, encoding and executable",
    )?;
    let string = |field: &str| {
        get(members, field)
            .map(|v| {
                ctx.string(
                    &format!("{path}.{field}"),
                    v,
                    &format!("{field} is a string"),
                )
            })
            .transpose()
    };
    let url = string("url")?;
    let local = string("local")?;
    let checksum = string("checksum")?;
    let os = string("os")?;
    let arch = string("arch")?;
    let encoding = string("encoding")?;
    let executable = match get(members, "executable") {
        None => None,
        Some(Json::Bool(b)) => Some(*b),
        Some(other) => {
            return Err(ctx.err(
                ManifestErrorKind::Shape,
                format!(
                    "{path}.executable is {}; executable is true or false",
                    other.describe()
                ),
            ));
        }
    };
    let shape = |detail: String| ctx.err(ManifestErrorKind::Shape, format!("{path} {detail}"));

    // Field combinations.
    let source = match (url, local) {
        (Some(_), Some(_)) => {
            return Err(shape(
                "has both url and local; a variant has exactly one".to_owned(),
            ));
        }
        (None, None) => {
            return Err(shape(
                "has neither url nor local; a variant has exactly one".to_owned(),
            ));
        }
        (Some(url), None) => {
            let checksum = checksum.ok_or_else(|| {
                shape(
                    "has a url but no checksum; a url variant states sha256:<64 lowercase hex> \
                     of its bytes"
                        .to_owned(),
                )
            })?;
            let checksum = Sha256Checksum::parse(&checksum).ok_or_else(|| {
                ctx.err(
                    ManifestErrorKind::Shape,
                    format!(
                        "{path}.checksum {} is not sha256: followed by 64 lowercase hex digits",
                        quoted(&checksum)
                    ),
                )
            })?;
            let encoding = encoding.unwrap_or_else(|| DEFAULT_ENCODING.as_str().to_owned());
            if !is_token(&encoding) {
                return Err(ctx.err(
                    ManifestErrorKind::Shape,
                    format!(
                        "{path}.encoding {} is not an encoding name; an encoding matches \
                         [a-z0-9_+]+",
                        quoted(&encoding)
                    ),
                ));
            }
            if executable.is_some() && Encoding::parse(&encoding).is_some_and(Encoding::is_archive)
            {
                return Err(shape(format!(
                    "has executable with the archive encoding {}; an archive's entries carry \
                     their own modes",
                    quoted(&encoding)
                )));
            }
            VariantSource::Url {
                url,
                checksum,
                encoding,
                executable: executable.unwrap_or(false),
            }
        }
        (None, Some(local)) => {
            if checksum.is_some() {
                return Err(shape(
                    "has a checksum on a local variant; a local asset is used in place, with no \
                     checksum"
                        .to_owned(),
                ));
            }
            if encoding.is_some() {
                return Err(shape(
                    "has an encoding on a local variant; a local file or directory is used as it \
                     is"
                    .to_owned(),
                ));
            }
            if executable.is_some() {
                return Err(shape(
                    "has executable on a local variant; a local file keeps its own mode".to_owned(),
                ));
            }
            VariantSource::Local { path: local }
        }
    };

    let platform = match (os, arch) {
        (None, None) => None,
        (Some(_), None) => {
            return Err(shape(
                "has os but no arch; a platform variant states both".to_owned(),
            ));
        }
        (None, Some(_)) => {
            return Err(shape(
                "has arch but no os; a platform variant states both".to_owned(),
            ));
        }
        (Some(os), Some(arch)) => {
            for (field, value) in [("os", &os), ("arch", &arch)] {
                if !is_token(value) {
                    return Err(ctx.err(
                        ManifestErrorKind::Shape,
                        format!(
                            "{path}.{field} {} is not a platform name; os and arch match \
                             [a-z0-9_+]+",
                            quoted(value)
                        ),
                    ));
                }
            }
            Some(Platform { os, arch })
        }
    };
    Ok(Variant { platform, source })
}

/// Step 3 for the assets: count, names, variant sets, then sources.
fn check_assets(
    ctx: &Ctx<'_>,
    raw: Vec<(String, Vec<Variant>)>,
    origin: ManifestOrigin,
) -> Result<BTreeMap<String, Asset>, ManifestError> {
    if raw.len() > MAX_ASSETS {
        return Err(ctx.err_has(
            ManifestErrorKind::AssetCount,
            format!(
                "lists {} assets; a manifest lists at most {}",
                thousands(raw.len()),
                thousands(MAX_ASSETS)
            ),
        ));
    }
    if let Some((name, _)) = raw.iter().find(|(name, _)| !is_asset_name(name)) {
        return Err(ctx.err(
            ManifestErrorKind::AssetName,
            format!(
                "asset name {} is not valid; an asset name matches {} and holds at most {} bytes",
                quoted(name),
                path::ASSET_NAME_RULE,
                path::MAX_ASSET_NAME_BYTES
            ),
        ));
    }

    let mut assets = BTreeMap::new();
    for (name, variants) in raw {
        let asset = check_variants(ctx, &name, variants)?;
        assets.insert(name, asset);
    }

    let is_local = |v: &Variant| matches!(v.source, VariantSource::Local { .. });
    let any_local = assets.values().flat_map(Asset::variants).any(is_local);
    let any_url = assets
        .values()
        .flat_map(Asset::variants)
        .any(|v| !is_local(v));
    if any_local && origin == ManifestOrigin::Url {
        return Err(ctx.err_has(
            ManifestErrorKind::LocalInUrlManifest,
            "has a local asset, but the manifest was fetched from a URL; local assets are for \
             path: manifests only",
        ));
    }
    if any_local && any_url {
        return Err(ctx.err_has(
            ManifestErrorKind::MixedSources,
            "mixes url and local assets; a manifest's assets are all url or all local",
        ));
    }
    for (name, asset) in &assets {
        for variant in asset.variants() {
            if let VariantSource::Local { path } = &variant.source
                && let Err(e) = url::check_local_path(path)
            {
                return Err(ctx.err(
                    ManifestErrorKind::LocalPath,
                    format!("asset {name} local {} {e}", quoted(path)),
                ));
            }
        }
    }
    Ok(assets)
}

/// One platform-less variant, or at most one per platform, never both; all
/// variants of one kind (D40).
fn check_variants(
    ctx: &Ctx<'_>,
    name: &str,
    variants: Vec<Variant>,
) -> Result<Asset, ManifestError> {
    let err = |detail: String| ctx.err(ManifestErrorKind::Variants, detail);
    let platformless = variants.iter().filter(|v| v.platform.is_none()).count();
    let variants = match (platformless, variants.len()) {
        (_, 0) => {
            return Err(err(format!(
                "asset {name} has no variants; list one for every platform, or one per platform"
            )));
        }
        (1, 1) => Variants::All(
            variants
                .into_iter()
                .next()
                .ok_or_else(|| err(format!("asset {name} has no variants")))?,
        ),
        (0, _) => {
            let mut variants = variants;
            variants.sort_by(|a, b| a.platform.cmp(&b.platform));
            if let Some(pair) = variants
                .windows(2)
                .find(|pair| matches!(pair, [a, b] if a.platform == b.platform))
                && let Some(Some(platform)) = pair.first().map(|v| v.platform.as_ref())
            {
                return Err(err(format!(
                    "asset {name} has two variants for {platform}; list at most one per platform"
                )));
            }
            Variants::PerPlatform(variants)
        }
        (n, total) if n == total => {
            return Err(err(format!(
                "asset {name} has {n} variants with no os and arch; list exactly one, or one per \
                 platform"
            )));
        }
        _ => {
            return Err(err(format!(
                "asset {name} mixes a variant with no os and arch with per-platform variants; \
                 list one variant for every platform, or one per platform"
            )));
        }
    };
    let asset = Asset { variants };
    let kinds: BTreeSet<_> = asset
        .variants()
        .filter_map(Variant::known_encoding)
        .map(Encoding::is_archive)
        .collect();
    if kinds.len() > 1 {
        return Err(err(format!(
            "asset {name} mixes file and archive encodings across its variants"
        )));
    }
    Ok(asset)
}

/// Steps 4–6: entry forms, `requires` agreement, entry paths.
fn check_entries(
    ctx: &Ctx<'_>,
    default: Option<&HostRef>,
    raw: Vec<(EntryKind, RawEntry)>,
    skipped: &[String],
    assets: &BTreeMap<String, Asset>,
) -> Result<Vec<Entry>, ManifestError> {
    let form = |detail: String| ctx.err(ManifestErrorKind::EntryForm, detail);

    // 4. Entry forms.
    if raw.is_empty() && skipped.is_empty() {
        return Err(form(
            "entries is empty; a plugin provides at least one kind".to_owned(),
        ));
    }
    let mut entries = Vec::with_capacity(raw.len());
    let mut default_used = false;
    for (kind, raw) in &raw {
        if let RawEntry::Plain(_) = raw {
            default_used = true;
            if default.is_none() {
                return Err(form(format!(
                    "entries.{kind} is a plain path, but the manifest has no host; add a \
                     top-level host, or give the entry its own"
                )));
            }
        }
    }
    for (kind, raw) in &raw {
        if let (RawEntry::Own { host, path }, Some(default)) = (raw, default)
            && host.name == default.name
        {
            return Err(form(format!(
                "entries.{kind} names host {}, the manifest's default; write it as the plain \
                 path {}",
                host.name,
                quoted(path)
            )));
        }
    }
    // A skipped entry may be the one that runs on the default host.
    if let Some(default) = default
        && !default_used
        && skipped.is_empty()
    {
        return Err(form(format!(
            "host {} runs no entry; remove it, or write an entry as a plain path",
            default.name
        )));
    }
    for (kind, raw) in raw {
        let (host, own_host, path) = match raw {
            RawEntry::Plain(path) => match default {
                Some(default) => (default.clone(), false, path),
                None => {
                    return Err(form(format!("entries.{kind} is a plain path, but no host")));
                }
            },
            RawEntry::Own { host, path } => (host, true, path),
        };
        entries.push((kind, host, own_host, path));
    }

    // 5. One `requires` per host, compared as JSON values; the first two
    // conflicting entries in kind order are named.
    let mut first_on_host: BTreeMap<&str, (EntryKind, &serde_json::Value)> = BTreeMap::new();
    for (kind, host, _, _) in &entries {
        match first_on_host.get(host.name.as_str()) {
            None => {
                first_on_host.insert(&host.name, (*kind, &host.requires));
            }
            Some((first_kind, first_requires)) if **first_requires != host.requires => {
                return Err(ctx.err(
                    ManifestErrorKind::RequiresConflict,
                    format!(
                        "entries.{first_kind} and entries.{kind} both run on {} with different \
                         requires, {} and {}; entries on one host state one requires",
                        host.name, first_requires, host.requires
                    ),
                ));
            }
            Some(_) => {}
        }
    }

    // 6. Entry paths against the assets.
    let path_err = |detail: String| ctx.err(ManifestErrorKind::EntryPath, detail);
    let mut checked = Vec::with_capacity(entries.len());
    for (kind, host, own_host, raw_path) in entries {
        let path = PluginPath::parse(&raw_path).map_err(|e| {
            path_err(format!(
                "entries.{kind} names {}, which is not a plugin path: {e}",
                quoted(&raw_path)
            ))
        })?;
        let asset_name = path.asset();
        let asset = assets.get(asset_name).ok_or_else(|| {
            path_err(format!(
                "entries.{kind} names asset {}, which the manifest does not list",
                quoted(asset_name)
            ))
        })?;
        if let Some(asset_kind) = asset.kind() {
            path.check_kind(asset_kind)
                .map_err(|e| path_err(path_kind_message(kind, &path, e)))?;
        }
        checked.push(Entry {
            kind,
            host,
            own_host,
            path,
        });
    }
    // One library for `core.native` (D25).
    let mut native = checked.iter().filter(|e| e.host.name == CORE_NATIVE);
    if let Some(first) = native.next()
        && let Some(other) = native.find(|e| e.path != first.path)
    {
        return Err(ctx.err(
            ManifestErrorKind::NativeLibraries,
            format!(
                "{CORE_NATIVE} loads one library; entries.{} names {} and entries.{} names {}",
                first.kind, first.path, other.kind, other.path
            ),
        ));
    }
    Ok(checked)
}

impl Manifest {
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            src: &self.src,
            name: Some(&self.name),
            pack: false,
        }
    }

    /// The plugin as a refusal names it.
    pub(crate) fn id(&self) -> PluginId {
        plugin_id(&self.name, Some(&self.version), &self.src)
    }

    /// The start-up assets: the ones `entries` name, fetched at load.
    pub fn startup_assets(&self) -> BTreeSet<&str> {
        self.entries.iter().map(|e| e.path.asset()).collect()
    }

    /// The entries grouped by host, hosts in bytewise name order, each host's
    /// entries in kind order: one `instantiate` per host (I23).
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

    /// Step 7 for the start-up assets, in name order, before any download:
    /// each has a variant for `platform`, then each selected variant's
    /// encoding is known and its url checks and resolves against `base`.
    pub fn select_startup(
        &self,
        platform: &Platform,
        base: &ManifestBase,
    ) -> Result<Vec<Selected<'_>>, ManifestError> {
        let startup = self.startup_assets();
        let mut picked = Vec::with_capacity(startup.len());
        for name in startup {
            let variant = self
                .assets
                .get(name)
                .and_then(|asset| asset.select(platform))
                .ok_or_else(|| {
                    ManifestError::new(
                        ManifestErrorKind::MissingVariant,
                        format!(
                            "plugin {} {} (manifest {}) has no asset {name} for {platform}",
                            quoted(&self.name),
                            self.version,
                            self.src
                        ),
                    )
                })?;
            picked.push((name, variant));
        }
        picked
            .into_iter()
            .map(|(name, variant)| self.check_selected(name, variant, base))
            .collect()
    }

    /// Step 7 for one asset fetched on first use: the plugin still loads
    /// when it has no variant for `platform`, so this fails at use.
    pub fn select_asset(
        &self,
        name: &str,
        platform: &Platform,
        base: &ManifestBase,
    ) -> Result<Selected<'_>, ManifestError> {
        let (name, asset) = self.assets.get_key_value(name).ok_or_else(|| {
            ManifestError::new(
                ManifestErrorKind::UnknownAsset,
                format!(
                    "plugin {} (manifest {}) lists no asset {}",
                    quoted(&self.name),
                    self.src,
                    quoted(name)
                ),
            )
        })?;
        let variant = asset.select(platform).ok_or_else(|| {
            ManifestError::new(
                ManifestErrorKind::MissingVariant,
                format!(
                    "plugin {} has no asset {name} for {platform}",
                    quoted(&self.name)
                ),
            )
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
        let ctx = self.ctx();
        match &variant.source {
            VariantSource::Url { url, encoding, .. } => {
                let known = Encoding::parse(encoding).ok_or_else(|| {
                    ctx.err(
                        ManifestErrorKind::UnknownEncoding,
                        format!(
                            "asset {name} encoding {} is not known to this heph; upgrade heph",
                            quoted(encoding)
                        ),
                    )
                })?;
                let source = resolve_url(url, base).map_err(|e| url_error(&ctx, name, url, &e))?;
                Ok(Selected {
                    name,
                    variant,
                    encoding: Some(known),
                    source,
                })
            }
            VariantSource::Local { path } => match base {
                ManifestBase::Path(manifest) => Ok(Selected {
                    name,
                    variant,
                    encoding: None,
                    source: ResolvedSource::Local {
                        written: path.clone(),
                        path: url::resolve_local(path, manifest),
                    },
                }),
                ManifestBase::Url(_) => Err(ctx.err_has(
                    ManifestErrorKind::LocalInUrlManifest,
                    "has a local asset, but the manifest was fetched from a URL; local assets \
                     are for path: manifests only",
                )),
            },
        }
    }

    /// What `heph tool plugin pack` alone adds: every `entries` key is a kind
    /// this heph knows. A loader skips an unknown one, so a misspelled kind
    /// would otherwise ship a plugin that is silently missing a component.
    pub fn check_entry_kinds(&self) -> Result<(), ManifestError> {
        let Some(key) = self.skipped_entries.first() else {
            return Ok(());
        };
        Err(self.ctx().err_has(
            ManifestErrorKind::Publish,
            format!(
                "has entries key {}, which this heph does not know; use one of {}, or a heph \
                 that knows it",
                quoted(key),
                EntryKind::ALL.map(EntryKind::key).join(", ")
            ),
        ))
    }

    /// What `heph tool plugin pack` and `check` add to the parse: every
    /// variant, not only this platform's, has a known `os`/`arch` and
    /// encoding and a url that checks (and, given a base, resolves). Plain
    /// `http` is a warning.
    pub fn check_publishable(
        &self,
        base: Option<&ManifestBase>,
    ) -> Result<Vec<PublishWarning>, ManifestError> {
        let ctx = self.ctx();
        let mut warnings = Vec::new();
        for (name, asset) in &self.assets {
            for variant in asset.variants() {
                if let Some(platform) = &variant.platform {
                    if !KNOWN_OS.contains(&platform.os.as_str()) {
                        return Err(ctx.err(
                            ManifestErrorKind::Publish,
                            format!(
                                "asset {name} os {} is not one heph publishes for; use {}",
                                quoted(&platform.os),
                                KNOWN_OS.join(" or ")
                            ),
                        ));
                    }
                    if !KNOWN_ARCH.contains(&platform.arch.as_str()) {
                        return Err(ctx.err(
                            ManifestErrorKind::Publish,
                            format!(
                                "asset {name} arch {} is not one heph publishes for; use {}",
                                quoted(&platform.arch),
                                KNOWN_ARCH.join(" or ")
                            ),
                        ));
                    }
                }
                let VariantSource::Url { url, encoding, .. } = &variant.source else {
                    continue;
                };
                if Encoding::parse(encoding).is_none() {
                    let known: Vec<&str> = Encoding::ALL.iter().map(|e| e.as_str()).collect();
                    return Err(ctx.err(
                        ManifestErrorKind::Publish,
                        format!(
                            "asset {name} encoding {} is not one of {}",
                            quoted(encoding),
                            known.join(", ")
                        ),
                    ));
                }
                let form = match base {
                    Some(base) => resolve_url(url, base).map(|_| ()),
                    None => check_url(url).map(|_| ()),
                };
                form.map_err(|e| url_error(&ctx, name, url, &e))?;
                if let Ok(UrlForm::Absolute { scheme: "http" }) = classify_url(url) {
                    warnings.push(PublishWarning {
                        asset: name.clone(),
                        message: format!(
                            "warning: {}: asset {name} url {} uses plain http; publish it over \
                             https",
                            ctx.prefix(),
                            quoted(&redact_url(url))
                        ),
                    });
                }
            }
        }
        Ok(warnings)
    }
}

fn url_error(ctx: &Ctx<'_>, asset: &str, url: &str, e: &UrlError) -> ManifestError {
    let kind = if e.is_upgrade() {
        ManifestErrorKind::UnknownScheme
    } else {
        ManifestErrorKind::Url
    };
    ctx.err(kind, e.message(asset, url))
}

#[cfg(test)]
mod tests;
