//! Where a manifest's assets are: a url, read and joined by the `url` crate,
//! or a `local` path inside the manifest's directory.
//!
//! No error here quotes a url, which may hold a password or a token.

use std::path::{Component, Path, PathBuf};

use ::url::{ParseError, Url};
use hcore::redact::redact_url;

/// Where a manifest was read from, as `.hephconfig` pins it: the base its
/// relative urls resolve against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestBase {
    /// A `url:` manifest: the url as written in `.hephconfig`, never a
    /// redirect target.
    Url(String),
    /// A `path:` manifest: its file path, `~/` expanded and joined to the
    /// workspace root as `.hephconfig` resolves it.
    Path(PathBuf),
}

/// Where the loader gets one asset variant's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSource {
    /// Fetched over http(s), then checksummed and stored. It may hold
    /// credentials: a message shows it through [`redact_url`].
    Url(Url),
    /// A relative url in a `path:` manifest: a file read, checksummed and
    /// stored like a download, never used in place.
    File { path: PathBuf },
    /// A `local` asset: used in place, with no checksum.
    Local { path: PathBuf },
}

impl ResolvedSource {
    /// `asset <name> (<url or path>)`, the url without its secrets.
    pub fn label(&self, asset: &str) -> String {
        match self {
            Self::Url(url) => format!("asset {asset} ({})", redact_url(url.as_str())),
            Self::File { path } | Self::Local { path } => {
                format!("asset {asset} ({})", path.display())
            }
        }
    }
}

const NOT_VALID: &str = "is not valid; write an https url, or a path relative to the manifest";

/// `url` when it is absolute and this heph fetches it, `None` when it is
/// relative to the manifest. An error reads after "asset <name> url".
pub fn check_url(url: &str) -> Result<Option<Url>, String> {
    // `tok_n:pw@h/a` is an absolute url without its scheme, not a file name.
    let host_like = |url: &str| {
        url.split('/')
            .next()
            .is_some_and(|s| s.contains([':', '@']))
    };
    match Url::parse(url) {
        Ok(absolute) if !absolute.has_host() => Err(NOT_VALID.to_owned()),
        Ok(absolute) if !matches!(absolute.scheme(), "https" | "http") => Err(format!(
            "scheme \"{}\" is not known to this heph; upgrade heph",
            absolute.scheme()
        )),
        Ok(absolute) => Ok(Some(absolute)),
        Err(ParseError::RelativeUrlWithoutBase) if !url.is_empty() && !host_like(url) => Ok(None),
        Err(_) => Err(NOT_VALID.to_owned()),
    }
}

/// Where the asset at `url` is: an absolute url itself, a relative one joined
/// to `base`.
pub fn resolve_url(url: &str, base: &ManifestBase) -> Result<ResolvedSource, String> {
    if let Some(absolute) = check_url(url)? {
        return Ok(ResolvedSource::Url(absolute));
    }
    match base {
        ManifestBase::Url(base) => Url::parse(base)
            .and_then(|base| base.join(url))
            .ok()
            .map(ResolvedSource::Url),
        ManifestBase::Path(manifest) => join_path(url, manifest),
    }
    .ok_or_else(|| NOT_VALID.to_owned())
}

fn join_path(url: &str, manifest: &Path) -> Option<ResolvedSource> {
    let base = Url::from_file_path(std::path::absolute(manifest).ok()?).ok()?;
    // Parsing removes the `..` a path may hold; `join` expects none in a base.
    let joined = Url::parse(base.as_str()).ok()?.join(url).ok()?;
    let path = joined.to_file_path().ok()?;
    Some(ResolvedSource::File { path })
}

/// Whether `local` names something inside the manifest's directory, or the
/// directory itself (`.`), without a `..` (I19).
pub fn is_local_path(local: &str) -> bool {
    !local.is_empty()
        && Path::new(local)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// The path of a `local` asset under the directory of `manifest`. It never
/// leaves that directory, even for a path [`is_local_path`] refuses.
pub fn resolve_local(local: &str, manifest: &Path) -> PathBuf {
    let mut out = manifest.parent().unwrap_or(Path::new("")).to_path_buf();
    out.extend(
        Path::new(local)
            .components()
            .filter(|c| matches!(c, Component::Normal(_))),
    );
    out
}
