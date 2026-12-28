//! Asset urls: the absolute form, the frozen v1 relative grammar, lexical
//! resolution against the manifest's pinned location, and redaction.
//!
//! No URL library decides anything here. The relative grammar is a frozen
//! fixture (I24): WHATWG and RFC 3986 disagree on `%`, `\` and `..`, so a
//! library upgrade could otherwise change which file two hephs fetch. The
//! grammar admits only unreserved characters and `/`, so there is nothing to
//! decode, and resolution is RFC 3986 section 5.2.4 dot-segment removal done
//! by hand, refusing a climb above the base's root instead of clamping it.

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// The longest relative url, in bytes.
pub const MAX_RELATIVE_URL_BYTES: usize = 1024;

/// The url schemes this heph fetches.
pub const KNOWN_SCHEMES: &[&str] = &["https", "http"];

/// Where a manifest was read from, as `.hephconfig` pins it: the base its
/// relative urls resolve against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestBase {
    /// A `url:` manifest: the url as written in `.hephconfig`, never a
    /// redirect target. Its query and fragment are dropped when resolving.
    Url(String),
    /// A `path:` manifest: its file path, `~/` expanded and joined to the
    /// workspace root as `.hephconfig` resolves it.
    Path(PathBuf),
}

impl ManifestBase {
    /// This base as messages show it: a url without userinfo, query or
    /// fragment, or the file path.
    pub fn shown(&self) -> String {
        match self {
            Self::Url(url) => redact_url(url),
            Self::Path(path) => path.display().to_string(),
        }
    }
}

/// What a url is, from its spelling alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlForm<'a> {
    /// `<scheme>://<authority>…`, the scheme lowercase.
    Absolute { scheme: &'a str },
    /// A path relative to the manifest, under the v1 grammar.
    Relative,
}

/// Why an asset url is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UrlError {
    /// The url is empty.
    Empty,
    /// A relative url over [`MAX_RELATIVE_URL_BYTES`].
    TooLong { len: usize },
    /// A relative url starting with `/` (`/a`, `//host/a`).
    LeadingSlash,
    /// A relative url holding a character outside the grammar.
    BadChar { c: char },
    /// A relative url with an empty segment (`a//b`, `./`, a trailing `/`).
    EmptySegment,
    /// A relative url whose last segment is `.` or `..`.
    NamesDirectory,
    /// A url holding `:` that is not `<scheme>://<authority>…`.
    MalformedAbsolute,
    /// An absolute url whose scheme has an uppercase letter.
    UppercaseScheme { lower: String },
    /// An absolute url whose scheme this heph does not fetch.
    UnknownScheme { scheme: String },
    /// A relative url whose `..` climbs above the base's root.
    ClimbsAboveRoot { base: String },
    /// A relative url that resolves to the manifest itself.
    ResolvesToManifest { resolved: String },
}

impl UrlError {
    /// Whether the fix is a newer heph rather than a different url.
    pub fn is_upgrade(&self) -> bool {
        matches!(self, Self::UnknownScheme { .. })
    }

    /// The message for asset `asset` whose url is `url`, as written.
    pub(super) fn message(&self, asset: &str, url: &str) -> String {
        let shown = redact_url(url);
        let shown = shown.escape_default();
        match self {
            Self::Empty => format!("asset {asset} has an empty url"),
            Self::TooLong { len } => format!(
                "asset {asset} url is {} bytes; a url holds at most {}",
                super::thousands(*len),
                super::thousands(MAX_RELATIVE_URL_BYTES)
            ),
            Self::LeadingSlash => format!(
                "asset {asset} url \"{shown}\" starts with \"/\"; write an absolute url, or a path \
                 relative to the manifest"
            ),
            Self::BadChar { c } => format!(
                "asset {asset} url \"{shown}\" holds \"{}\"; a relative url holds only A-Z, a-z, \
                 0-9, \".\", \"_\", \"~\", \"-\" and \"/\"",
                c.escape_default()
            ),
            Self::EmptySegment => format!("asset {asset} url \"{shown}\" has an empty segment"),
            Self::NamesDirectory => {
                format!("asset {asset} url \"{shown}\" names a directory; name a file")
            }
            Self::MalformedAbsolute => format!(
                "asset {asset} url \"{shown}\" is not a valid absolute url; write \
                 <scheme>://<host>/<path>, or a relative url without \":\""
            ),
            Self::UppercaseScheme { lower } => {
                format!("asset {asset} url \"{shown}\" has an uppercase scheme; write {lower}")
            }
            Self::UnknownScheme { scheme } => format!(
                "asset {asset} url scheme \"{}\" is not known to this heph; upgrade heph",
                scheme.escape_default()
            ),
            Self::ClimbsAboveRoot { base } => {
                format!("asset {asset} url \"{shown}\" climbs above the root of {base}")
            }
            Self::ResolvesToManifest { resolved } => format!(
                "asset {asset} url \"{shown}\" resolves to the manifest itself ({resolved}); name \
                 the asset's own file"
            ),
        }
    }
}

/// Classifies `url` by its spelling and checks it: a url holding `:` is
/// absolute and must be `<scheme>://<authority>…` with a lowercase scheme;
/// any other url is relative and must match the v1 grammar. Does not check
/// that the scheme is known ([`check_url`] does).
pub fn classify_url(url: &str) -> Result<UrlForm<'_>, UrlError> {
    if url.is_empty() {
        return Err(UrlError::Empty);
    }
    match url.split_once(':') {
        Some((scheme, rest)) => {
            let mut chars = scheme.chars();
            let scheme_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            let authority = rest
                .strip_prefix("//")
                .map(|r| r.split(['/', '?', '#']).next().unwrap_or(""));
            let clean = !url.chars().any(|c| c.is_control() || c.is_whitespace());
            if !scheme_ok || !clean || authority.is_none_or(str::is_empty) {
                return Err(UrlError::MalformedAbsolute);
            }
            if scheme.chars().any(|c| c.is_ascii_uppercase()) {
                return Err(UrlError::UppercaseScheme {
                    lower: scheme.to_ascii_lowercase(),
                });
            }
            Ok(UrlForm::Absolute { scheme })
        }
        None => {
            check_relative_url(url)?;
            Ok(UrlForm::Relative)
        }
    }
}

/// The v1 relative grammar: `segment ("/" segment)*`, a segment `.`, `..` or
/// `[A-Za-z0-9._~-]+`; no leading `/`; at most 1,024 bytes; a last segment of
/// `.` or `..` names a directory and is refused.
fn check_relative_url(url: &str) -> Result<(), UrlError> {
    if url.is_empty() {
        return Err(UrlError::Empty);
    }
    if url.len() > MAX_RELATIVE_URL_BYTES {
        return Err(UrlError::TooLong { len: url.len() });
    }
    if url.starts_with('/') {
        return Err(UrlError::LeadingSlash);
    }
    if let Some(c) = url
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-' | '/')))
    {
        return Err(UrlError::BadChar { c });
    }
    if url.split('/').any(str::is_empty) {
        return Err(UrlError::EmptySegment);
    }
    if matches!(url.rsplit('/').next(), Some("." | "..")) {
        return Err(UrlError::NamesDirectory);
    }
    Ok(())
}

/// Checks `url` as the loader does on the variant this platform selects:
/// [`classify_url`], then an absolute url's scheme must be one this heph
/// fetches.
pub fn check_url(url: &str) -> Result<UrlForm<'_>, UrlError> {
    let form = classify_url(url)?;
    if let UrlForm::Absolute { scheme } = form
        && !KNOWN_SCHEMES.contains(&scheme)
    {
        return Err(UrlError::UnknownScheme {
            scheme: scheme.to_owned(),
        });
    }
    Ok(form)
}

/// `url` with its userinfo, query and fragment removed, for messages and
/// `--json`. Lexical: the authority is everything between `://` and the next
/// `/`, so a `?` or `#` written inside userinfo still goes with it. A url
/// without `://`, which nothing is fetched from, loses the same, and is
/// `<redacted>` if that leaves nothing.
pub fn redact_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            let host = host.split(['?', '#']).next().unwrap_or("");
            let path = path.split(['?', '#']).next().unwrap_or("");
            format!("{scheme}://{host}{path}")
        }
        // Not `<scheme>://…`: where its parts are is a guess, which this
        // helper makes. It cuts at the first `?` or `#`, which can be in a
        // password: `u:p?w@h`. That is not told from `a:b?to=me@h`.
        None => {
            let (before, after) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
            if before.contains(':') && after.contains('@') {
                return "<redacted>".to_owned();
            }
            match hfetch::redact_url(url).as_ref() {
                "" if !url.is_empty() => "<redacted>".to_owned(),
                shown => shown.to_owned(),
            }
        }
    }
}

/// An http(s) url an asset is fetched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetUrl {
    /// The url as the manifest writes it, when it is relative.
    written: Option<String>,
    /// The url to fetch: userinfo kept, since the base's credentials reach
    /// only the base's own origin.
    fetch: String,
}

impl AssetUrl {
    /// The url to fetch.
    pub fn fetch_url(&self) -> &str {
        &self.fetch
    }

    /// The relative url as written, if the manifest wrote one.
    pub fn written(&self) -> Option<&str> {
        self.written.as_deref()
    }

    /// The url as messages and `--json` show it: no userinfo, no query.
    pub fn shown(&self) -> String {
        redact_url(&self.fetch)
    }
}

/// Where the loader gets one asset variant's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSource {
    /// Fetched over http(s), then checksummed and stored.
    Url(AssetUrl),
    /// A relative url in a `path:` manifest: the file beside the manifest,
    /// read, checksummed and stored like a download, never used in place.
    File { written: String, path: PathBuf },
    /// A `local` asset: used in place, with no checksum.
    Local { written: String, path: PathBuf },
}

impl ResolvedSource {
    /// `asset <name> (<as written> → <resolved>)`, the url shown without
    /// userinfo or query; an absolute url shows once.
    pub fn label(&self, asset: &str) -> String {
        match self {
            Self::Url(url) => match url.written() {
                Some(written) => format!("asset {asset} ({written} \u{2192} {})", url.shown()),
                None => format!("asset {asset} ({})", url.shown()),
            },
            Self::File { written, path } | Self::Local { written, path } => {
                format!("asset {asset} ({written} \u{2192} {})", path.display())
            }
        }
    }
}

impl fmt::Display for AssetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown())
    }
}

/// Resolves a url already checked by [`check_url`] against `base`: an
/// absolute url as written, a relative one lexically against the base's
/// directory.
pub fn resolve_url(url: &str, base: &ManifestBase) -> Result<ResolvedSource, UrlError> {
    match check_url(url)? {
        UrlForm::Absolute { .. } => Ok(ResolvedSource::Url(AssetUrl {
            written: None,
            fetch: url.to_owned(),
        })),
        UrlForm::Relative => match base {
            ManifestBase::Url(base_url) => resolve_against_url(url, base_url).map(|fetch| {
                ResolvedSource::Url(AssetUrl {
                    written: Some(url.to_owned()),
                    fetch,
                })
            }),
            ManifestBase::Path(manifest) => {
                resolve_against_path(url, manifest).map(|path| ResolvedSource::File {
                    written: url.to_owned(),
                    path,
                })
            }
        },
    }
}

/// Removes dot segments from `segments` pushed onto `stack`, refusing a `..`
/// with nothing left to pop.
fn push_segments<'a>(
    stack: &mut Vec<&'a str>,
    segments: impl IntoIterator<Item = &'a str>,
) -> Result<(), ()> {
    for segment in segments {
        match segment {
            "." => {}
            ".." => {
                stack.pop().ok_or(())?;
            }
            s => stack.push(s),
        }
    }
    Ok(())
}

fn resolve_against_url(url: &str, base: &str) -> Result<String, UrlError> {
    // The base without its query and fragment: the pinned location.
    let base = base.split(['?', '#']).next().unwrap_or("");
    let climb = || UrlError::ClimbsAboveRoot {
        base: redact_url(base),
    };
    let (scheme, rest) = base.split_once("://").ok_or_else(climb)?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    // The path's segments after its root `/`; the last is the manifest file.
    let base_segments: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
    let (_, dir) = base_segments.split_last().unwrap_or((&"", &[]));

    let mut stack = Vec::new();
    push_segments(&mut stack, dir.iter().copied())
        .and_then(|()| push_segments(&mut stack, url.split('/')))
        .map_err(|()| climb())?;
    let resolved_path = format!("/{}", stack.join("/"));

    let mut manifest = Vec::new();
    push_segments(&mut manifest, base_segments.iter().copied()).map_err(|()| climb())?;
    let resolved = format!("{scheme}://{authority}{resolved_path}");
    if resolved_path == format!("/{}", manifest.join("/")) {
        return Err(UrlError::ResolvesToManifest {
            resolved: redact_url(&resolved),
        });
    }
    Ok(resolved)
}

/// Lexical components of `path`: whether it is rooted, and its normal
/// components with `.` and `..` removed; `Err` on a `..` above the start.
fn lexical_components(path: &Path) -> Result<(bool, Vec<&std::ffi::OsStr>), ()> {
    let mut rooted = false;
    let mut stack = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop().ok_or(())?;
            }
            Component::Normal(name) => stack.push(name),
        }
    }
    Ok((rooted, stack))
}

fn resolve_against_path(url: &str, manifest: &Path) -> Result<PathBuf, UrlError> {
    let climb = || UrlError::ClimbsAboveRoot {
        base: manifest.display().to_string(),
    };
    let dir = manifest.parent().unwrap_or(Path::new(""));
    let (rooted, mut stack) = lexical_components(dir).map_err(|()| climb())?;
    for segment in url.split('/') {
        match segment {
            "." => {}
            ".." => {
                stack.pop().ok_or_else(climb)?;
            }
            s => stack.push(std::ffi::OsStr::new(s)),
        }
    }
    let build = |rooted: bool, parts: &[&std::ffi::OsStr]| {
        let mut out = if rooted {
            PathBuf::from("/")
        } else {
            PathBuf::new()
        };
        out.extend(parts);
        out
    };
    let resolved = build(rooted, &stack);
    if let Ok((m_rooted, m_parts)) = lexical_components(manifest)
        && resolved == build(m_rooted, &m_parts)
    {
        return Err(UrlError::ResolvesToManifest {
            resolved: resolved.display().to_string(),
        });
    }
    Ok(resolved)
}

/// Why a `local` path is refused: it must stay inside the manifest's
/// directory (I19).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalPathError {
    /// The path is empty.
    Empty,
    /// The path is absolute.
    Absolute,
    /// The path holds a control character (NUL included).
    ControlChar { c: char },
    /// The path has an empty segment (`a//b`, a trailing `/`).
    EmptySegment,
    /// A `..` climbs out of the manifest's directory.
    Leaves,
}

impl fmt::Display for LocalPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("is empty; name a file or directory beside the manifest"),
            Self::Absolute => f.write_str(
                "is absolute; a local path is relative to the manifest's directory and stays \
                 inside it",
            ),
            Self::ControlChar { c } => {
                write!(f, "holds the control character \"{}\"", c.escape_default())
            }
            Self::EmptySegment => f.write_str("has an empty segment"),
            Self::Leaves => {
                f.write_str("leaves the manifest's directory; a local path stays inside it")
            }
        }
    }
}

/// Checks a `local` path lexically: relative, no empty segment or control
/// character, and no `..` that leaves the manifest's directory. `.` names
/// the directory itself.
pub fn check_local_path(local: &str) -> Result<(), LocalPathError> {
    if local.is_empty() {
        return Err(LocalPathError::Empty);
    }
    if local.starts_with('/') {
        return Err(LocalPathError::Absolute);
    }
    if let Some(c) = local.chars().find(|c| c.is_control()) {
        return Err(LocalPathError::ControlChar { c });
    }
    if local.split('/').any(str::is_empty) {
        return Err(LocalPathError::EmptySegment);
    }
    let mut stack = Vec::new();
    push_segments(&mut stack, local.split('/')).map_err(|()| LocalPathError::Leaves)
}

/// The path of a `local` asset checked by [`check_local_path`], under the
/// directory of `manifest`.
pub fn resolve_local(local: &str, manifest: &Path) -> PathBuf {
    let mut out = manifest.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut stack = Vec::new();
    // A path that leaves the directory was refused at parse; resolving one
    // anyway stays in the directory rather than climbing.
    if push_segments(&mut stack, local.split('/')).is_ok() {
        out.extend(stack);
    }
    out
}
