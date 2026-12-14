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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpsHost {
    /// The host suffix claimed, lower case, matched on a label boundary:
    /// `example.com` claims `example.com` and `a.example.com`, never
    /// `anexample.com`. When two backends' suffixes both match, the longer
    /// one claims the host.
    pub suffix: String,
    /// How a URI on a claimed host is written, tried in order: the first
    /// whose [`host`](HostRewrite::host) pattern matches the whole host
    /// applies. When none does, the URI is still refused, naming only the
    /// backend's first scheme.
    pub rewrites: Vec<HostRewrite>,
}

/// One way of writing a claimed host's URI on the backend's scheme.
///
/// [`host`](Self::host) is a pattern over the whole host: literal text,
/// `*` for any run of characters (possibly empty), and `{name}` for a
/// non-empty run captured as `name`. A capture takes as much as it can, so
/// `{bucket}.s3.*` captures `a.b` from `a.b.s3.x.example.com`.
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
/// trimmed from the rendered `uri`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostRewrite {
    /// The pattern the whole host must match.
    pub host: String,
    /// The URI on one of the backend's schemes (`<scheme>://…`).
    pub uri: String,
    /// The cache options the rewritten URI needs, by key, each a template.
    pub options: BTreeMap<String, String>,
}

/// What a backend says of an `https://` URI on a host it claims.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl BackendDecl {
    /// The longest of this backend's [`https_hosts`](Self::https_hosts)
    /// suffixes that claims `host` (lower case), if any.
    pub fn https_suffix(&self, host: &str) -> Option<&HttpsHost> {
        self.https_hosts
            .iter()
            .filter(|h| host_under(host, &h.suffix))
            .max_by_key(|h| h.suffix.len())
    }

    /// What this backend says of an `https://` URI with `host` (lower case)
    /// and `path` (as the URI spells it, leading `/` included), when one of
    /// its suffixes claims the host. A fully qualified host (trailing dot)
    /// is matched and rendered without its dot.
    pub fn claim_https(&self, host: &str, path: &str) -> Option<HostClaim> {
        let host = unqualified(host);
        let claimed = self.https_suffix(host)?;
        let scheme = self.schemes.first()?.clone();
        let path = path.trim_start_matches('/');
        let (first, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut claim = HostClaim {
            suffix: claimed.suffix.clone(),
            scheme,
            rewrite: None,
            options: BTreeMap::new(),
        };
        let Some((rule, captures)) = claimed
            .rewrites
            .iter()
            .find_map(|r| Some((r, match_host(&r.host, host)?)))
        else {
            return Some(claim);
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
    /// malformed pattern is [`valid_host_pattern`]'s to refuse.
    pub fn unrenderable(&self) -> Option<&str> {
        let pieces = pieces(&self.host)?;
        let captures: Vec<(&str, &str)> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Capture(name) => Some((*name, "x")),
                Piece::Literal(_) | Piece::Any => None,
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
    /// `*`: any run, possibly empty.
    Any,
    /// `{name}`: a non-empty run, captured.
    Capture(&'a str),
}

/// `pattern` split into its pieces; `None` when a `{` is not closed.
fn pieces(pattern: &str) -> Option<Vec<Piece<'_>>> {
    let mut out = Vec::new();
    let mut rest = pattern;
    while !rest.is_empty() {
        let next = rest.find(['*', '{']).unwrap_or(rest.len());
        if next > 0 {
            out.push(Piece::Literal(rest.get(..next)?));
            rest = rest.get(next..)?;
            continue;
        }
        if let Some(after) = rest.strip_prefix('*') {
            out.push(Piece::Any);
            rest = after;
        } else {
            let close = rest.find('}')?;
            out.push(Piece::Capture(rest.get(1..close)?));
            rest = rest.get(close + 1..)?;
        }
    }
    Some(out)
}

/// Whether `pattern` is well formed: every `{` closed, every capture named
/// with `[a-z_]+` and not a placeholder's name.
pub fn valid_host_pattern(pattern: &str) -> bool {
    pieces(pattern).is_some_and(|ps| {
        ps.iter().all(|p| match p {
            Piece::Capture(name) => {
                !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                    && !["host", "path", "first", "rest"].contains(name)
            }
            Piece::Literal(_) | Piece::Any => true,
        })
    })
}

/// The captures of `pattern` over the whole of `host`, when it matches.
fn match_host<'a>(pattern: &'a str, host: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let pieces = pieces(pattern)?;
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
        Piece::Any | Piece::Capture(_) => {
            let min = usize::from(matches!(piece, Piece::Capture(_)));
            for end in (min..=text.len()).rev() {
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
                    rewrite("api*.store.example", "blob://{first}/{rest}", &[]),
                    rewrite("{bucket}.api.*", "blob://{bucket}/{path}", &[]),
                ],
            },
            HttpsHost {
                suffix: "compat.example".into(),
                rewrites: vec![rewrite(
                    "*",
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
        // Claimed, no rule matches.
        let c = d.claim_https("other.store.example", "/b/k").unwrap();
        assert_eq!((c.rewrite, c.options.len()), (None, 0));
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
                rewrites: vec![],
            },
            HttpsHost {
                suffix: "deep.example".into(),
                rewrites: vec![rewrite("*", "blob://{first}", &[])],
            },
        ]);
        let c = d.claim_https("a.deep.example", "/b").unwrap();
        assert_eq!(c.suffix, "deep.example");
        assert_eq!(c.rewrite.as_deref(), Some("blob://b"));
    }

    #[test]
    fn patterns_are_checked() {
        assert!(valid_host_pattern("{bucket}.s-*.example"));
        assert!(valid_host_pattern("*"));
        assert!(!valid_host_pattern("{bucket.example"));
        assert!(!valid_host_pattern("{}.example"));
        assert!(!valid_host_pattern("{Bucket}.example"));
        assert!(!valid_host_pattern("{host}.example"));
        // A capture is never empty; `*` may be.
        assert_eq!(match_host("{a}x", "x"), None);
        assert_eq!(match_host("*x", "x"), Some(vec![]));
        assert_eq!(
            match_host("a{b}-{c}", "a1-2-3"),
            Some(vec![("b", "1-2"), ("c", "3")])
        );
        assert_eq!(match_host("a", "ab"), None);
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
