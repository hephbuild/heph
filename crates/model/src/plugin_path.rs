//! Asset names and plugin paths: the one grammar `entries`,
//! `heph.plugin.file`, `hplugin_sdk::plugin_file` and the
//! `//@heph/plugin/<plugin>:file@path="…"` address share.

use std::fmt;

/// `n` with a comma every three digits, as messages print counts.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The longest asset name, in bytes.
pub const MAX_ASSET_NAME_BYTES: usize = 64;
/// The longest component of a path inside an asset, in bytes.
pub const MAX_COMPONENT_BYTES: usize = 255;
/// The longest plugin path, `<asset>/<relpath>`, in bytes.
pub const MAX_PLUGIN_PATH_BYTES: usize = 1024;

/// The asset-name rule as messages print it.
pub const ASSET_NAME_RULE: &str = "[a-z0-9][a-z0-9._-]*";

/// Whether `name` is an asset name: `[a-z0-9][a-z0-9._-]*`, at most 64
/// bytes. Lowercase ASCII only, so two assets never collide on a
/// case-insensitive or normalizing filesystem.
pub fn is_asset_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_ASSET_NAME_BYTES
        && matches!(bytes.next(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// A file in a plugin's namespace: `<asset>` (a file asset) or
/// `<asset>/<relpath>` (a file inside an archive asset), split at the first
/// `/`. Whether the asset is a file or an archive is not part of the grammar:
/// [`PluginPath::check_kind`] checks it against the asset.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginPath {
    path: String,
}

/// Why a string is not a [`PluginPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginPathError {
    /// The path is empty.
    Empty,
    /// The path is over [`MAX_PLUGIN_PATH_BYTES`].
    TooLong { len: usize },
    /// The part before the first `/` is not an asset name.
    AssetName { name: String },
    /// A relpath segment is empty: `a//b`, or a trailing `/`.
    EmptySegment,
    /// A relpath segment is `.` or `..`.
    DotSegment { segment: &'static str },
    /// A relpath holds `\`.
    Backslash,
    /// A relpath holds a control character (NUL included).
    ControlChar { c: char },
    /// A relpath component is over [`MAX_COMPONENT_BYTES`].
    ComponentTooLong { len: usize },
}

impl fmt::Display for PluginPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a plugin path is <asset> or <asset>/<relpath>, not empty"),
            Self::TooLong { len } => write!(
                f,
                "it is {} bytes; a plugin path holds at most {}",
                thousands(*len),
                thousands(MAX_PLUGIN_PATH_BYTES)
            ),
            Self::AssetName { name } => write!(
                f,
                "\"{}\" is not an asset name; an asset name matches {ASSET_NAME_RULE} and holds \
                 at most {MAX_ASSET_NAME_BYTES} bytes",
                name.escape_default()
            ),
            Self::EmptySegment => f.write_str("it has an empty segment"),
            Self::DotSegment { segment } => write!(f, "it has a \"{segment}\" segment"),
            Self::Backslash => f.write_str("it holds \"\\\\\""),
            Self::ControlChar { c } => {
                write!(
                    f,
                    "it holds the control character \"{}\"",
                    c.escape_default()
                )
            }
            Self::ComponentTooLong { len } => write!(
                f,
                "it has a {}-byte component; a component holds at most {MAX_COMPONENT_BYTES}",
                thousands(*len)
            ),
        }
    }
}

impl std::error::Error for PluginPathError {}

/// Why a [`PluginPath`] does not fit the asset it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKindError {
    /// An archive asset named without a relpath.
    ArchiveWithoutRelpath,
    /// A relpath on a file asset.
    RelpathOnFile,
}

/// What an asset gives the namespace: a file `<name>`, or a directory
/// `<name>/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetKind {
    /// A file encoding, or a `local` file.
    File,
    /// An archive encoding, or a `local` directory.
    Archive,
}

impl PluginPath {
    /// Parses `path` under the plugin-path grammar.
    pub fn parse(path: &str) -> Result<Self, PluginPathError> {
        if path.is_empty() {
            return Err(PluginPathError::Empty);
        }
        if path.len() > MAX_PLUGIN_PATH_BYTES {
            return Err(PluginPathError::TooLong { len: path.len() });
        }
        let (asset, relpath) = match path.split_once('/') {
            Some((asset, relpath)) => (asset, Some(relpath)),
            None => (path, None),
        };
        if !is_asset_name(asset) {
            return Err(PluginPathError::AssetName {
                name: asset.to_owned(),
            });
        }
        if let Some(relpath) = relpath {
            check_relpath(relpath)?;
        }
        Ok(Self {
            path: path.to_owned(),
        })
    }

    /// The whole path, as written.
    pub fn as_str(&self) -> &str {
        &self.path
    }

    /// The asset it names: the part before the first `/`.
    pub fn asset(&self) -> &str {
        self.path
            .split_once('/')
            .map_or(self.path.as_str(), |(asset, _)| asset)
    }

    /// The path inside an archive asset: the part after the first `/`.
    pub fn relpath(&self) -> Option<&str> {
        self.path.split_once('/').map(|(_, rel)| rel)
    }

    /// Checks the path against the kind of the asset it names: an archive
    /// asset needs a relpath, a file asset refuses one.
    pub fn check_kind(&self, kind: AssetKind) -> Result<(), PathKindError> {
        match (kind, self.relpath()) {
            (AssetKind::Archive, None) => Err(PathKindError::ArchiveWithoutRelpath),
            (AssetKind::File, Some(_)) => Err(PathKindError::RelpathOnFile),
            _ => Ok(()),
        }
    }
}

impl fmt::Display for PluginPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

/// Every relpath segment is non-empty, not `.` or `..`, holds no `\`, NUL or
/// control character, and is at most [`MAX_COMPONENT_BYTES`].
fn check_relpath(relpath: &str) -> Result<(), PluginPathError> {
    for segment in relpath.split('/') {
        match segment {
            "" => return Err(PluginPathError::EmptySegment),
            "." => return Err(PluginPathError::DotSegment { segment: "." }),
            ".." => return Err(PluginPathError::DotSegment { segment: ".." }),
            _ => {}
        }
        if let Some(c) = segment.chars().find(|c| c.is_control()) {
            return Err(PluginPathError::ControlChar { c });
        }
        if segment.contains('\\') {
            return Err(PluginPathError::Backslash);
        }
        if segment.len() > MAX_COMPONENT_BYTES {
            return Err(PluginPathError::ComponentTooLong { len: segment.len() });
        }
    }
    Ok(())
}
