//! The `https://` hosts a backend's store answers on (G9). A cache URI on one
//! of them, read as a plain HTTP cache, would reach the store unsigned, so
//! the host refuses it and names the URI on the backend's own scheme. The
//! knowledge of which host belongs to which store is the backend's: it
//! declares the hosts as data ([`HttpsHost`]) and the host only matches them.
//!
//! The matching lives here, beside the declaration, so a backend's unit tests
//! run the same code the host does ([`BackendDecl::claim_https`]).

use super::BackendDecl;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// An `https://` host suffix a backend claims, and how a URI on it is
/// written on the backend's own scheme.
///
/// A host is claimed only when it falls under [`suffix`](Self::suffix)
/// **and** one of the [`rewrites`](Self::rewrites)' host patterns matches
/// it whole. Every other host under the suffix (another service of the same
/// provider: an API gateway, a load balancer) is not the store's, and stays
/// a plain HTTP cache. A suffix with no rewrite claims no host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HttpsHost {
    /// The host suffix, lower case, matched on a label boundary:
    /// `example.com` covers `example.com` and `a.example.com`, never
    /// `anexample.com`. When two suffixes both claim a host, within a
    /// backend or across backends, the longer one claims it.
    pub suffix: String,
    /// The store's hosts under the suffix and how a URI on each is written,
    /// tried in order: the first whose [`host`](HostRewrite::host) pattern
    /// matches the whole host applies. When its `uri` cannot be rendered
    /// (no path to take a bucket from), the URI is still refused, naming
    /// only the backend's first scheme.
    pub rewrites: Vec<HostRewrite>,
}

impl HttpsHost {
    pub fn new(suffix: impl Into<String>, rewrites: Vec<HostRewrite>) -> Self {
        Self {
            suffix: suffix.into(),
            rewrites,
        }
    }
}

/// One way of writing a claimed host's URI on the backend's scheme.
///
/// [`host`](Self::host) is a pattern over the whole host: literal text,
/// `*` for a run within one label (possibly empty, never a `.`), `**` for
/// any run of characters (possibly empty, across labels), and `{name}` for
/// a non-empty run captured as `name` (across labels, so a dotted bucket
/// stays whole). A capture takes as much as it can, so `{bucket}.st.**`
/// captures `a.b` from `a.b.st.x.example.com`. `*` keeps a pattern to the
/// shape it names: `st-*.example.com` matches `st-eu.example.com`, never
/// `st-lb.eu.other.example.com`.
///
/// [`uri`](Self::uri) and each [`options`](Self::options) value are
/// templates over the captures and four placeholders:
/// - `{host}`: the whole host;
/// - `{path}`: the URI's path without its leading `/` (may be empty);
/// - `{first}`: the path's first segment;
/// - `{rest}`: the path after its first segment (may be empty).
///
/// A template that uses `{first}` renders nothing when the path is empty:
/// a `uri` then gives no rewrite, an option is left out. Trailing `/` are
/// trimmed from the rendered `uri`, and one with nothing left after its
/// `://` gives no rewrite either.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HostRewrite {
    /// The pattern the whole host must match.
    pub host: String,
    /// The URI on one of the backend's schemes (`<scheme>://…`).
    pub uri: String,
    /// The cache options the rewritten URI needs, by key, each a template.
    pub options: BTreeMap<String, String>,
}

impl HostRewrite {
    pub fn new(host: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            uri: uri.into(),
            options: BTreeMap::new(),
        }
    }

    pub fn with_options(mut self, options: BTreeMap<String, String>) -> Self {
        self.options = options;
        self
    }
}

/// What a backend says of an `https://` URI on a host it claims.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HostClaim {
    /// The suffix that claimed the host.
    pub suffix: String,
    /// The backend's scheme the URI belongs on, without `://`.
    pub scheme: String,
    /// The URI on [`scheme`](Self::scheme), when the URI says enough to
    /// write it.
    pub rewrite: Option<String>,
    /// The options the rewrite needs.
    pub options: BTreeMap<String, String>,
}

impl HostClaim {
    /// A claim that names no rewrite.
    pub fn new(suffix: impl Into<String>, scheme: impl Into<String>) -> Self {
        Self {
            suffix: suffix.into(),
            scheme: scheme.into(),
            rewrite: None,
            options: BTreeMap::new(),
        }
    }
}

/// `host` without the trailing dot of a fully qualified name:
/// `a.example.com.` is the host `a.example.com`.
fn unqualified(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

/// Whether `host` (lower case, fully qualified or not) falls under `suffix`
/// on a label boundary.
pub fn host_under(host: &str, suffix: &str) -> bool {
    !suffix.is_empty()
        && unqualified(host)
            .strip_suffix(suffix)
            .is_some_and(|head| head.is_empty() || head.ends_with('.'))
}

impl HttpsHost {
    /// The first rule whose pattern matches the whole of `host` (lower case,
    /// unqualified), with its captures; `None` when this suffix does not
    /// claim `host`.
    fn rule_for<'a>(&'a self, host: &'a str) -> Option<(&'a HostRewrite, Vec<(&'a str, &'a str)>)> {
        if !host_under(host, &self.suffix) {
            return None;
        }
        self.rewrites
            .iter()
            .find_map(|r| Some((r, match_host(&r.host, host)?)))
    }
}

impl BackendDecl {
    /// The longest of this backend's [`https_hosts`](Self::https_hosts)
    /// suffixes that claims `host` (lower case), if any: one the host falls
    /// under and one of whose rewrites' patterns matches it.
    pub fn https_suffix(&self, host: &str) -> Option<&HttpsHost> {
        let host = unqualified(host);
        self.https_hosts
            .iter()
            .filter(|h| h.rule_for(host).is_some())
            .max_by_key(|h| h.suffix.len())
    }

    /// What this backend says of an `https://` URI with `host` (lower case)
    /// and `path` (as the URI spells it, leading `/` included), when one of
    /// its suffixes claims the host. A fully qualified host (trailing dot)
    /// is matched and rendered without its dot.
    pub fn claim_https(&self, host: &str, path: &str) -> Option<HostClaim> {
        let host = unqualified(host);
        let claimed = self.https_suffix(host)?;
        let (rule, captures) = claimed.rule_for(host)?;
        let scheme = self.schemes.first()?.clone();
        let path = path.trim_start_matches('/');
        let (first, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut claim = HostClaim {
            suffix: claimed.suffix.clone(),
            scheme,
            rewrite: None,
            options: BTreeMap::new(),
        };
        let vars = Vars {
            captures: &captures,
            host,
            path,
            first,
            rest,
        };
        claim.rewrite = vars
            .render(&rule.uri)
            // Nothing after `://` names no store: no rewrite to offer.
            .filter(|uri| {
                uri.split_once("://")
                    .is_none_or(|(_, rest)| !rest.trim_end_matches('/').is_empty())
            })
            .map(|uri| uri.trim_end_matches('/').to_owned());
        claim.options = rule
            .options
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), vars.render(v)?)))
            .collect();
        Some(claim)
    }
}

impl HostRewrite {
    /// The first of this rule's templates (its `uri`, then each option
    /// value) that could never render: it names a placeholder that is
    /// neither one of the four nor captured by its own [`host`](Self::host)
    /// pattern, or leaves a `{` open. `None` when every one renders. A
    /// malformed pattern is [`check_host_pattern`]'s to refuse.
    pub fn unrenderable(&self) -> Option<&str> {
        let pieces = pieces(&self.host).ok()?;
        let captures: Vec<(&str, &str)> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Capture(name) => Some((*name, "x")),
                Piece::Literal(_) | Piece::Label | Piece::Any => None,
            })
            .collect();
        let vars = Vars {
            captures: &captures,
            host: "x.example",
            path: "p/q",
            first: "p",
            rest: "q",
        };
        std::iter::once(&self.uri)
            .chain(self.options.values())
            .find(|t| vars.render(t).is_none())
            .map(String::as_str)
    }
}

/// What a template is rendered from.
struct Vars<'a> {
    captures: &'a [(&'a str, &'a str)],
    host: &'a str,
    path: &'a str,
    first: &'a str,
    rest: &'a str,
}

impl Vars<'_> {
    /// `template` with each placeholder replaced; `None` when it uses
    /// `{first}` and the path is empty, or names a placeholder that is not
    /// one.
    fn render(&self, template: &str) -> Option<String> {
        let mut out = String::with_capacity(template.len() + self.host.len());
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            out.push_str(rest.get(..open)?);
            let after = rest.get(open + 1..)?;
            let close = after.find('}')?;
            let name = after.get(..close)?;
            let value = match name {
                "host" => self.host,
                "path" => self.path,
                "rest" => self.rest,
                "first" if self.first.is_empty() => return None,
                "first" => self.first,
                other => self
                    .captures
                    .iter()
                    .find(|(n, _)| *n == other)
                    .map(|(_, v)| *v)?,
            };
            out.push_str(value);
            rest = after.get(close + 1..)?;
        }
        out.push_str(rest);
        Some(out)
    }
}

/// One piece of a host pattern.
#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Literal(&'a str),
    /// `*`: a run within one label, possibly empty.
    Label,
    /// `**`: any run, possibly empty.
    Any,
    /// `{name}`: a non-empty run, captured.
    Capture(&'a str),
}

/// The rule a [`HostRewrite::host`] pattern breaks. Displayed, it completes
/// "the pattern …, which".
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostPatternError {
    /// A `{` with no `}` after it.
    OpenCapture,
    /// More than two `*` in a row.
    LongStarRun,
    /// A literal character that no lower-case host holds.
    Character(char),
    /// A capture with no name: `{}`.
    UnnamedCapture,
    /// A capture whose name is not of `[a-z_]+`.
    CaptureName(String),
    /// A capture named as one of the four placeholders of a template.
    PlaceholderName(String),
    /// Two captures of one name.
    RepeatedCapture(String),
}

impl std::fmt::Display for HostPatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OpenCapture => f.write_str("does not close a `{`"),
            Self::LongStarRun => f.write_str("holds more than two `*` in a row"),
            Self::Character(c) => write!(
                f,
                "holds {c:?}: outside a capture, a pattern holds only `a-z`, `0-9`, `.`, `_`, \
                 `-` and `*`, since hosts are matched in lower case"
            ),
            Self::UnnamedCapture => f.write_str("holds a capture with no name, `{}`"),
            Self::CaptureName(name) => write!(
                f,
                "names a capture {name:?}: a capture's name holds only `a-z` and `_`"
            ),
            Self::PlaceholderName(name) => write!(
                f,
                "names a capture `{name}`, which a template reads as its own placeholder"
            ),
            Self::RepeatedCapture(name) => write!(f, "names two captures `{name}`"),
        }
    }
}

impl std::error::Error for HostPatternError {}

/// `pattern` split into its pieces, unless a `{` is not closed or a run of
/// `*` is longer than two.
fn pieces(pattern: &str) -> Result<Vec<Piece<'_>>, HostPatternError> {
    let mut out = Vec::new();
    let mut rest = pattern;
    while !rest.is_empty() {
        rest = if let Some(after) = rest.strip_prefix("**") {
            if after.starts_with('*') {
                return Err(HostPatternError::LongStarRun);
            }
            out.push(Piece::Any);
            after
        } else if let Some(after) = rest.strip_prefix('*') {
            out.push(Piece::Label);
            after
        } else if let Some(after) = rest.strip_prefix('{') {
            let (name, after) = after.split_once('}').ok_or(HostPatternError::OpenCapture)?;
            out.push(Piece::Capture(name));
            after
        } else {
            let (literal, after) = rest.split_at(rest.find(['*', '{']).unwrap_or(rest.len()));
            out.push(Piece::Literal(literal));
            after
        };
    }
    Ok(out)
}

/// Refuse a `pattern` that is not well formed: every `{` closed, no run of more than
/// two `*`, every literal of `[a-z0-9._-]` (what a lower-case host holds),
/// every capture named with `[a-z_]+`, once, and not a placeholder's name.
pub fn check_host_pattern(pattern: &str) -> Result<(), HostPatternError> {
    let mut named = std::collections::BTreeSet::new();
    for piece in pieces(pattern)? {
        match piece {
            Piece::Capture("") => return Err(HostPatternError::UnnamedCapture),
            Piece::Capture(name) => {
                if !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                    return Err(HostPatternError::CaptureName(name.to_owned()));
                }
                if ["host", "path", "first", "rest"].contains(&name) {
                    return Err(HostPatternError::PlaceholderName(name.to_owned()));
                }
                if !named.insert(name) {
                    return Err(HostPatternError::RepeatedCapture(name.to_owned()));
                }
            }
            Piece::Literal(literal) => {
                let held = |c: char| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                };
                if let Some(c) = literal.chars().find(|c| !held(*c)) {
                    return Err(HostPatternError::Character(c));
                }
            }
            Piece::Label | Piece::Any => {}
        }
    }
    Ok(())
}

/// The captures of `pattern` over the whole of `host`, when it matches.
fn match_host<'a>(pattern: &'a str, host: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let pieces = pieces(pattern).ok()?;
    let mut captures = Vec::new();
    match_from(&pieces, host, &mut captures).then_some(captures)
}

/// Backtracking match of `pieces` over the whole of `text`; a wildcard tries
/// its longest run first. Host names are short and patterns hold a few
/// pieces, so the search stays small.
fn match_from<'a>(
    pieces: &[Piece<'a>],
    text: &'a str,
    captures: &mut Vec<(&'a str, &'a str)>,
) -> bool {
    let Some((piece, tail)) = pieces.split_first() else {
        return text.is_empty();
    };
    match piece {
        Piece::Literal(lit) => text
            .strip_prefix(lit)
            .is_some_and(|after| match_from(tail, after, captures)),
        Piece::Label | Piece::Any | Piece::Capture(_) => {
            let min = usize::from(matches!(piece, Piece::Capture(_)));
            // `*` stops at the label's end; the others may cross a dot.
            let max = match piece {
                Piece::Label => text.find('.').unwrap_or(text.len()),
                _ => text.len(),
            };
            for end in (min..=max).rev() {
                let (Some(run), Some(after)) = (text.get(..end), text.get(end..)) else {
                    continue;
                };
                let mark = captures.len();
                if let Piece::Capture(name) = piece {
                    captures.push((name, run));
                }
                if match_from(tail, after, captures) {
                    return true;
                }
                captures.truncate(mark);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(hosts: Vec<HttpsHost>) -> BackendDecl {
        BackendDecl {
            schemes: vec!["blob".into(), "blobx".into()],
            https_hosts: hosts,
            ..BackendDecl::default()
        }
    }

    fn rewrite(host: &str, uri: &str, options: &[(&str, &str)]) -> HostRewrite {
        HostRewrite {
            host: host.into(),
            uri: uri.into(),
            options: options
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn fixture() -> BackendDecl {
        decl(vec![
            HttpsHost {
                suffix: "store.example".into(),
                rewrites: vec![
                    rewrite("api.**", "blob://{first}/{rest}", &[]),
                    rewrite("{bucket}.api.**", "blob://{bucket}/{path}", &[]),
                ],
            },
            HttpsHost {
                suffix: "compat.example".into(),
                rewrites: vec![rewrite(
                    "**",
                    "blob://{first}/{rest}",
                    &[("endpoint", "https://{host}")],
                )],
            },
        ])
    }

    #[test]
    fn a_suffix_claims_on_a_label_boundary_only() {
        assert!(host_under("store.example", "store.example"));
        assert!(host_under("a.b.store.example", "store.example"));
        assert!(!host_under("mystore.example", "store.example"));
        assert!(!host_under("store.example.org", "store.example"));
        assert!(!host_under("x", ""));
        assert_eq!(fixture().claim_https("mystore.example", "/b/k"), None);
    }

    /// A fully qualified host names the same host: it is claimed, and the
    /// rewrite and options render it without the dot.
    #[test]
    fn a_trailing_dot_is_the_same_host() {
        assert!(host_under("a.store.example.", "store.example"));
        assert!(!host_under("mystore.example.", "store.example"));
        let d = fixture();
        let c = d.claim_https("bkt.api.store.example.", "/p").unwrap();
        assert_eq!(c.rewrite.as_deref(), Some("blob://bkt/p"));
        let c = d.claim_https("acct.compat.example.", "/b/k").unwrap();
        assert_eq!(
            c.options.get("endpoint").map(String::as_str),
            Some("https://acct.compat.example")
        );
    }

    #[test]
    fn path_and_host_styles_rewrite() {
        let d = fixture();
        let c = d.claim_https("api.eu.store.example", "/bkt/a/b/").unwrap();
        assert_eq!(c.scheme, "blob", "the first scheme is named");
        assert_eq!(c.rewrite.as_deref(), Some("blob://bkt/a/b"));
        let c = d.claim_https("api.eu.store.example", "/bkt").unwrap();
        assert_eq!(c.rewrite.as_deref(), Some("blob://bkt"));
        // No bucket in the path: still claimed, with no rewrite.
        let c = d.claim_https("api.eu.store.example", "/").unwrap();
        assert_eq!(c.rewrite, None);
        // Host style: the longest capture, so a dotted bucket stays whole.
        let c = d
            .claim_https("my.bkt.api.eu.store.example", "/p/q")
            .unwrap();
        assert_eq!(c.rewrite.as_deref(), Some("blob://my.bkt/p/q"));
        let c = d.claim_https("bkt.api.store.example", "").unwrap();
        assert_eq!(c.rewrite.as_deref(), Some("blob://bkt"));
    }

    /// A host under a suffix that none of its rewrites' patterns matches is
    /// not the store's: it is not claimed, so it stays a plain HTTP cache.
    #[test]
    fn a_host_no_pattern_matches_is_not_claimed() {
        let d = fixture();
        assert_eq!(d.claim_https("other.store.example", "/b/k"), None);
        assert_eq!(d.claim_https("store.example", "/b/k"), None);
        assert_eq!(d.https_suffix("other.store.example."), None);
        let none = decl(vec![HttpsHost {
            suffix: "store.example".into(),
            rewrites: vec![],
        }]);
        assert_eq!(none.claim_https("api.store.example", "/b"), None);
    }

    #[test]
    fn options_render_from_the_host() {
        let c = fixture()
            .claim_https("acct.compat.example", "/bkt/x")
            .unwrap();
        assert_eq!(c.rewrite.as_deref(), Some("blob://bkt/x"));
        assert_eq!(
            c.options.get("endpoint").map(String::as_str),
            Some("https://acct.compat.example")
        );
        let c = fixture().claim_https("acct.compat.example", "").unwrap();
        assert_eq!(c.rewrite, None);
        assert_eq!(c.options.len(), 1, "an option without `{{first}}` stays");
    }

    #[test]
    fn the_longest_suffix_wins_within_a_backend() {
        let d = decl(vec![
            HttpsHost {
                suffix: "example".into(),
                rewrites: vec![rewrite("**", "blobx://{first}", &[])],
            },
            HttpsHost {
                suffix: "deep.example".into(),
                rewrites: vec![rewrite("a.**", "blob://{first}", &[])],
            },
        ]);
        let c = d.claim_https("a.deep.example", "/b").unwrap();
        assert_eq!(c.suffix, "deep.example");
        assert_eq!(c.rewrite.as_deref(), Some("blob://b"));
        // The longer suffix does not claim what its patterns do not match;
        // the shorter one still does.
        let c = d.claim_https("b.deep.example", "/b").unwrap();
        assert_eq!(c.suffix, "example");
        assert_eq!(c.rewrite.as_deref(), Some("blobx://b"));
    }

    #[test]
    fn patterns_are_checked() {
        use HostPatternError as E;
        for good in ["{bucket}.s-*.example", "*", "**"] {
            assert_eq!(check_host_pattern(good), Ok(()), "{good:?}");
        }
        for (bad, why) in [
            ("***.example", E::LongStarRun),
            ("{bucket.example", E::OpenCapture),
            ("{}.example", E::UnnamedCapture),
            ("{Bucket}.example", E::CaptureName("Bucket".to_owned())),
            ("{a{b}.example", E::CaptureName("a{b".to_owned())),
            ("{host}.example", E::PlaceholderName("host".to_owned())),
        ] {
            assert_eq!(check_host_pattern(bad), Err(why), "{bad:?}");
        }
        // A capture is never empty; `*` may be.
        assert_eq!(match_host("{a}x", "x"), None);
        assert_eq!(match_host("*x", "x"), Some(vec![]));
        assert_eq!(
            match_host("a{b}-{c}", "a1-2-3"),
            Some(vec![("b", "1-2"), ("c", "3")])
        );
        assert_eq!(match_host("a", "ab"), None);
    }

    /// A template would silently take one of the two runs.
    #[test]
    fn a_capture_name_used_twice_is_refused() {
        let twice = Err(HostPatternError::RepeatedCapture("a".to_owned()));
        for bad in ["{a}.x.{a}", "{a}{a}", "{a}.{b}.{a}.example"] {
            assert_eq!(check_host_pattern(bad), twice, "{bad:?}");
        }
        assert_eq!(check_host_pattern("{a}.{b}.example"), Ok(()));
        // A name another one starts with is another name.
        assert_eq!(check_host_pattern("{a}.{ab}.example"), Ok(()));
    }

    /// Hosts are matched in lower case: any other literal matches none. The
    /// refusal says which character it is.
    #[test]
    fn a_literal_no_host_holds_is_refused() {
        assert_eq!(check_host_pattern("st-1_x.example"), Ok(()));
        for (bad, c) in [
            ("St.example", 'S'),
            ("{a}.Example", 'E'),
            ("st .example", ' '),
            ("st/x", '/'),
            ("st:443", ':'),
            ("st}.example", '}'),
            ("st\u{e9}.example", '\u{e9}'),
            ("st\n.example", '\n'),
        ] {
            assert_eq!(
                check_host_pattern(bad),
                Err(HostPatternError::Character(c)),
                "{bad:?}"
            );
        }
    }

    /// The host is still claimed: only the rewrite the user would be told
    /// to write is missing, since it would name nothing.
    #[test]
    fn a_uri_that_renders_to_nothing_is_no_rewrite() {
        let d = decl(vec![HttpsHost {
            suffix: "st.example".into(),
            rewrites: vec![rewrite("*.st.example", "blob://{path}", &[])],
        }]);
        for path in ["", "/", "///"] {
            let claim = d.claim_https("eu.st.example", path).expect("claimed");
            assert_eq!(claim.rewrite, None, "{path:?}");
            assert_eq!(claim.suffix, "st.example");
        }
        let claim = d.claim_https("eu.st.example", "/b/").expect("claimed");
        assert_eq!(claim.rewrite.as_deref(), Some("blob://b"));
    }

    /// `*` stays within one label; `**` and a capture cross dots.
    #[test]
    fn a_single_star_never_crosses_a_label() {
        assert_eq!(match_host("st-*.example", "st-eu-1.example"), Some(vec![]));
        assert_eq!(match_host("st-*.example", "st-.example"), Some(vec![]));
        assert_eq!(match_host("st-*.example", "st-lb-1.eu.lb.example"), None);
        assert_eq!(match_host("*", "a.b"), None);
        assert_eq!(match_host("*", "ab"), Some(vec![]));
        assert_eq!(match_host("**", "a.b"), Some(vec![]));
        assert_eq!(match_host("a.*.c", "a.b.c"), Some(vec![]));
        assert_eq!(match_host("a.*.c", "a.b.x.c"), None);
        assert_eq!(match_host("a.**.c", "a.b.x.c"), Some(vec![]));
        assert_eq!(
            match_host("{bucket}.st.**", "my.b.st.eu.example"),
            Some(vec![("bucket", "my.b")])
        );
    }

    #[test]
    fn a_template_naming_an_unknown_placeholder_renders_nothing() {
        let vars = Vars {
            captures: &[],
            host: "h",
            path: "",
            first: "",
            rest: "",
        };
        assert_eq!(vars.render("x://{nope}"), None);
        assert_eq!(vars.render("x://{host"), None);
        assert_eq!(vars.render("x://{host}/{path}").as_deref(), Some("x://h/"));
    }

    /// A rule's templates are checked against its own pattern's captures: a
    /// capture another rule makes, a typo or an open `{` never renders.
    #[test]
    fn a_rule_names_the_template_it_could_never_render() {
        let ok = rewrite(
            "{acct}.api.*",
            "blob://{acct}/{first}/{rest}",
            &[("endpoint", "https://{host}/{path}")],
        );
        assert_eq!(ok.unrenderable(), None);
        let other = rewrite("api.*", "blob://{acct}/{path}", &[]);
        assert_eq!(other.unrenderable(), Some("blob://{acct}/{path}"));
        let open = rewrite("*", "blob://{first}", &[("endpoint", "https://{host")]);
        assert_eq!(open.unrenderable(), Some("https://{host"));
        let typo = rewrite("*", "blob://{frist}", &[]);
        assert_eq!(typo.unrenderable(), Some("blob://{frist}"));
    }
}
