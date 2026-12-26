//! Whether everything a `nix` target reads is locked to one commit.
//!
//! The answer decides whether the target's dependents may be keyed on its
//! `hashin`, which nothing checks later. So each function here is an
//! allow-list: wrongly "unlocked" costs speed, wrongly "locked" can serve
//! results built against another nixpkgs.

/// The commit a message shows where the author has to fill one in.
const COMMIT_PLACEHOLDER: &str = "<40-digit commit>";

/// What in a `packages` expression can fetch a source of its own.
const FETCHERS: &[&str] = &[
    "builtins",
    "getFlake",
    "fetchTree",
    "fetchGit",
    "fetchTarball",
    "fetchMercurial",
];

/// What keeps the config alone from deciding the output. `Display` says why,
/// and [`fix`](Self::fix) what to write instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unlocked<'a> {
    /// The `nixpkgs` reference.
    Nixpkgs(&'a str),
    System(&'a str),
    /// A `packages` entry that has one of [`FETCHERS`] in it.
    Packages {
        entry: &'a str,
        fetcher: &'static str,
    },
}

impl std::fmt::Display for Unlocked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nixpkgs(r) if lacks_commit(r) => {
                write!(f, "`nixpkgs = {r:?}` does not name one full commit")
            }
            Self::Nixpkgs(r) => write!(
                f,
                "`nixpkgs = {r:?}` is not in a form heph accepts as pinned"
            ),
            Self::System(s) => write!(f, "`system = {s:?}` is not a plain system name"),
            Self::Packages { entry, fetcher } => write!(
                f,
                "`{fetcher}` in the `packages` entry {entry:?} can read a source that `nixpkgs` \
                 does not pin"
            ),
        }
    }
}

impl Unlocked<'_> {
    /// What the author has to do, to follow "to avoid it, ". It never names a
    /// repository other than the author's own.
    pub(super) fn fix(&self) -> String {
        match self {
            Self::Nixpkgs(r) => match pinned_form(r) {
                Some(form) => {
                    format!("pin it: nixpkgs = \"{form}\" (`nix flake metadata` prints the commit)")
                }
                None => format!(
                    "name the repository and a commit in one of these forms: \
                     `github:<owner>/<repo>/{COMMIT_PLACEHOLDER}`, \
                     `git+https://<host>/<path>?rev={COMMIT_PLACEHOLDER}`, \
                     `git+ssh://<host>/<path>?rev={COMMIT_PLACEHOLDER}`"
                ),
            },
            Self::System(_) => {
                "set `system` to a nix system name, such as \"x86_64-linux\"".to_owned()
            }
            Self::Packages { .. } => "take packages from `pkgs` only".to_owned(),
        }
    }
}

/// The first thing found that keeps the config alone from deciding the output;
/// `None` when every reference in it is locked.
pub(super) fn unlocked<'a>(
    nixpkgs: &'a str,
    packages: &'a [String],
    system: &'a str,
) -> Option<Unlocked<'a>> {
    if !is_commit_locked(nixpkgs) {
        return Some(Unlocked::Nixpkgs(nixpkgs));
    }
    // Spliced into the expression inside quotes, which another character
    // could close.
    if system.is_empty()
        || !system
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Some(Unlocked::System(system));
    }
    packages.iter().find_map(|entry| {
        let fetcher = FETCHERS.iter().find(|w| entry.contains(**w))?;
        Some(Unlocked::Packages { entry, fetcher })
    })
}

/// The part of a flake reference before its `?`, of a kind that can be locked.
struct Repo<'a> {
    /// It without its `rev`.
    base: &'a str,
    /// What follows a `github:` repository, as written.
    rev: Option<&'a str>,
    /// `git+https:` or `git+ssh:`, rather than `github:`.
    git: bool,
}

impl<'a> Repo<'a> {
    fn parse(base: &'a str) -> Option<Self> {
        if let Some(rest) = base.strip_prefix("github:") {
            let mut parts = rest.splitn(3, '/');
            let named = is_name(parts.next()?) && is_name(parts.next()?);
            let rev = parts.next();
            let base = match rev {
                Some(rev) => base.strip_suffix(rev)?.strip_suffix('/')?,
                None => base,
            };
            return named.then_some(Self {
                base,
                rev,
                git: false,
            });
        }
        let rest = base
            .strip_prefix("git+https://")
            .or_else(|| base.strip_prefix("git+ssh://"))?;
        let mut segments = rest.split('/');
        let shaped = segments.clone().count() >= 2 && segments.all(is_url_segment);
        shaped.then_some(Self {
            base,
            rev: None,
            git: true,
        })
    }
}

/// Splits a flake reference at its `?`.
fn split_query(r: &str) -> (&str, Option<&str>) {
    match r.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (r, None),
    }
}

/// Whether `value` may stand for the parameter `key` of a locked reference.
/// Not `rev`, which each caller treats on its own.
fn is_locked_param(key: &str, value: &str, git: bool) -> bool {
    match key {
        "narHash" => is_nar_hash(value),
        "dir" => is_plain_value(value),
        "ref" | "shallow" | "submodules" => git && is_plain_value(value),
        _ => false,
    }
}

/// Whether the flake reference `r` names exactly one full commit of one
/// repository, whatever machine reads it.
pub(super) fn is_commit_locked(r: &str) -> bool {
    let (base, query) = split_query(r);
    let Some(repo) = Repo::parse(base) else {
        return false;
    };

    let mut query_rev = None;
    let mut seen: Vec<&str> = Vec::new();
    for param in query.into_iter().flat_map(|q| q.split('&')) {
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        if seen.contains(&key) {
            return false;
        }
        seen.push(key);
        let ok = match key {
            "rev" => {
                query_rev = Some(value);
                true
            }
            key => is_locked_param(key, value, repo.git),
        };
        if !ok {
            return false;
        }
    }
    match (repo.rev, query_rev) {
        (Some(rev), None) | (None, Some(rev)) => is_full_commit(rev),
        _ => false,
    }
}

/// `locked`, as `nix flake metadata` prints it, in the form to paste into
/// `nixpkgs`: without its `narHash`, which the commit implies. `None` when it
/// names no commit (a tarball, a local path).
pub(super) fn pinned_ref(locked: &str) -> Option<String> {
    if !is_commit_locked(locked) {
        return None;
    }
    let Some((base, query)) = locked.split_once('?') else {
        return Some(locked.to_owned());
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.starts_with("narHash="))
        .collect();
    Some(if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    })
}

/// Whether `r` is of a kind that can be locked and gives no full commit, so
/// that the commit is what it lacks.
fn lacks_commit(r: &str) -> bool {
    let (base, query) = split_query(r);
    let Some(repo) = Repo::parse(base) else {
        return false;
    };
    let query_revs = query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter_map(|p| p.strip_prefix("rev="));
    !repo.rev.into_iter().chain(query_revs).any(is_full_commit)
}

/// `r` with a commit to fill in, for a message written before nix resolved
/// anything. It keeps the repository and what else a locked reference may
/// have. `None` when `r` is not of a kind that can be locked.
fn pinned_form(r: &str) -> Option<String> {
    let (base, query) = split_query(r);
    let repo = Repo::parse(base)?;
    let mut kept: Vec<(&str, &str)> = Vec::new();
    for (key, value) in query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter_map(|p| p.split_once('='))
    {
        // The hash is of the source it named, not of the commit to come.
        if key != "narHash"
            && is_locked_param(key, value, repo.git)
            && kept.iter().all(|(k, _)| *k != key)
        {
            kept.push((key, value));
        }
    }
    let mut out = if repo.git {
        kept.push(("rev", COMMIT_PLACEHOLDER));
        repo.base.to_owned()
    } else {
        format!("{}/{COMMIT_PLACEHOLDER}", repo.base)
    };
    for (i, (key, value)) in kept.iter().enumerate() {
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(key);
        out.push('=');
        out.push_str(value);
    }
    Some(out)
}

fn is_full_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A GitHub owner or repository.
fn is_name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// One `/`-separated part of a git URL, its host (with user and port) included.
fn is_url_segment(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'~' | b':' | b'=' | b'@' | b'+' | b'-')
        })
}

fn is_plain_value(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'/' | b'+' | b'-')
        })
}

/// An SRI hash, its `+`, `/` and `=` percent-encoded or not.
fn is_nar_hash(s: &str) -> bool {
    let decoded = s
        .replace("%2B", "+")
        .replace("%2F", "/")
        .replace("%3D", "=");
    !decoded.is_empty()
        && decoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The spec's table (I7). `REV` in a row stands for a full commit.
    #[test]
    fn is_commit_locked_table() {
        let locked = [
            "github:NixOS/nixpkgs/REV",
            "github:NixOS/nixpkgs?rev=REV",
            "github:NixOS/nixpkgs/REV?dir=x",
            "github:NixOS/nixpkgs?dir=x/y&rev=REV",
            "github:NixOS/nixpkgs/REV?narHash=sha256-ab%2Bc%2Fd%3D",
            "github:NixOS/nixpkgs/REV?narHash=sha256-ab+c/d=",
            "git+https://h/r.git?ref=main&rev=REV",
            "git+https://h:8443/~u/r?rev=REV&shallow=1&submodules=1",
            "git+ssh://git@h/r?rev=REV",
        ];
        let unlocked = [
            // Left out of the first version.
            "gitlab:o/r/REV",
            "sourcehut:~u/r/REV",
            // A branch or a ref.
            "github:NixOS/nixpkgs",
            "github:NixOS/nixpkgs/nixos-unstable",
            "github:NixOS/nixpkgs?ref=REV",
            // Not exactly one full commit.
            "github:NixOS/nixpkgs/0123456789ab",
            "github:NixOS/nixpkgs/0123456789abcdef0123456789abcdef0123456",
            "github:NixOS/nixpkgs/REV0",
            "github:NixOS/nixpkgs/REV0123456789abcdef01234567",
            "github:NixOS/nixpkgs/0123456789ABCDEF0123456789ABCDEF01234567",
            "github:NixOS/nixpkgs?rev=",
            "github:NixOS/nixpkgs?REV=REV",
            // Two answers.
            "github:NixOS/nixpkgs/REV?rev=REV",
            "github:NixOS/nixpkgs?rev=REV&rev=REV",
            "git+https://h/r?rev=REV&rev=REV",
            // Any server can answer for the commit.
            "github:NixOS/nixpkgs/REV?host=h",
            // The machine's registry picks the repository.
            "nixpkgs/REV",
            "flake:nixpkgs/REV",
            "nixpkgs",
            // Shape.
            "github:NixOS/nixpkgs/refs/REV",
            "github:NixOS/REV",
            "gitlab:g/sub/r/REV",
            "github:NixOS//REV",
            "github:/nixpkgs/REV",
            "github:../nixpkgs/REV",
            "github://NixOS/nixpkgs/REV",
            "github:NixOS/nixpkgs/REV/",
            "github:NixOS/nixpkgs/REV?",
            "github:NixOS/nixpkgs/REV?dir=x&",
            "github:NixOS/nixpkgs/REV?dir",
            "github:NixOS/nixpkgs/REV?dir=",
            "github:NixOS/nixpkgs/REV?dir=x?rev=REV",
            "git+https://h/r/?rev=REV",
            "git+https://h?rev=REV",
            "git+https:///r?rev=REV",
            // No `rev`, or a scheme that is not listed.
            "git+https://h/r?ref=main",
            "git+https://h/r/REV",
            "git+http://h/r?rev=REV",
            "git+file:///r?rev=REV",
            "git://h/r?rev=REV",
            "GITHUB:NixOS/nixpkgs/REV",
            // Not a commit.
            "REV",
            "path:/x?rev=REV",
            "/x",
            ".",
            "https://h/REV.tar.gz",
            "https://h/REV.tar.gz?narHash=sha256-abc%3D",
            // Charset or key.
            "github:NixOS/nixpkgs/REV?lastModified=1",
            "github:NixOS/nixpkgs/REV?shallow=1",
            "github:NixOS/nixpkgs?%72ev=REV",
            "github:NixOS/nixpkgs/REV?dir=%2B",
            "github:NixOS/nixpkgs/REV?narHash=sha256-%2b",
            "github:NixOS/nixpkgs/REV#x",
            "github:NixOS/nixpkgs/REV?dir=x#y",
            "github:NixOS/nixpkgs/REV\"",
            "github:NixOS/nixpkgs/REV?dir=\"",
            "github:NixOS/${x}/REV",
            "github:NixOS/{x}/REV",
            "github:NixOS/nixpkgs/REV ",
            " github:NixOS/nixpkgs/REV",
            "github:NixOS/nixpkgs/REV\n",
            "github:NixOS/nixpkgé/REV",
            "",
        ];
        for (want, rows) in [(true, &locked[..]), (false, &unlocked[..])] {
            for row in rows {
                // `REV=` is a row of its own: the key in upper case.
                let r = row
                    .replace("REV=REV", "KEY=REV")
                    .replace("REV", REV)
                    .replace("KEY=", "REV=");
                assert_eq!(is_commit_locked(&r), want, "{r:?}");
            }
        }
    }

    /// A second source anywhere in the config makes the target unlocked.
    #[test]
    fn everything_must_be_locked() {
        let nixpkgs = format!("github:NixOS/nixpkgs/{REV}");
        let reason = |package: &str, system: &str| {
            let packages = ["pkgs.jq".to_owned(), package.to_owned()];
            unlocked(&nixpkgs, &packages, system).map(|r| r.to_string())
        };
        for package in [
            "pkgs.ripgrep",
            "(pkgs.google-cloud-sdk.withExtraComponents [ pkgs.x.y ])",
            "(pkgs.callPackage (pkgs.fetchFromGitHub { rev = \"a\"; hash = \"b\"; }) {})",
        ] {
            assert_eq!(reason(package, "x86_64-linux"), None, "{package}");
        }
        for package in [
            "(builtins.getFlake \"github:o/r/main\").packages.x",
            "(__getFlake \"github:o/r/main\").packages.x",
            "(import (fetchTarball \"https://h/x.tar.gz\") {}).x",
            "(import (fetchGit \"https://h/x\") {}).x",
        ] {
            let r = reason(package, "x86_64-linux").expect(package);
            assert!(r.contains("`packages`"), "{r}");
        }
        for system in ["", "x\".y", "x86_64-linux ", "${x}"] {
            let r = reason("pkgs.ripgrep", system).expect(system);
            assert!(r.contains("`system"), "{r}");
        }
    }

    /// The message fits the reason, and what it says to write is locked and
    /// names the author's own repository, or none.
    #[test]
    fn the_fix_fits_the_reason() {
        const NO_COMMIT: &str = "does not name one full commit";
        const FORM: &str = "is not in a form heph accepts as pinned";
        let sha = |s: &str| s.replace("REV", REV);
        for (nixpkgs, why, pinned) in [
            (
                "github:o/r/main",
                NO_COMMIT,
                Some("github:o/r/<40-digit commit>"),
            ),
            (
                "github:o/r",
                NO_COMMIT,
                Some("github:o/r/<40-digit commit>"),
            ),
            (
                "github:o/r/0123456",
                NO_COMMIT,
                Some("github:o/r/<40-digit commit>"),
            ),
            (
                "github:o/r?ref=REV&dir=x",
                NO_COMMIT,
                Some("github:o/r/<40-digit commit>?dir=x"),
            ),
            (
                "github:o/r/feature/x",
                NO_COMMIT,
                Some("github:o/r/<40-digit commit>"),
            ),
            // It has a commit: something else is wrong with it.
            (
                "github:o/r/REV?host=h&narHash=sha256-a%3D",
                FORM,
                Some("github:o/r/<40-digit commit>"),
            ),
            (
                "git+https://h/r.git?ref=main&dir=x&ref=b&lastModified=1",
                NO_COMMIT,
                Some("git+https://h/r.git?ref=main&dir=x&rev=<40-digit commit>"),
            ),
            (
                "git+ssh://git@h/r?rev=abc",
                NO_COMMIT,
                Some("git+ssh://git@h/r?rev=<40-digit commit>"),
            ),
            // Kinds that are not accepted, whatever they name.
            ("gitlab:o/r/REV", FORM, None),
            ("https://h/x.tar.gz", FORM, None),
            ("nixpkgs", FORM, None),
            ("nixpkgs/REV", FORM, None),
            ("path:/x", FORM, None),
            ("github:o", FORM, None),
            ("git+http://h/r?rev=REV", FORM, None),
            ("", FORM, None),
        ] {
            let nixpkgs = sha(nixpkgs);
            let r = unlocked(&nixpkgs, &[], "x86_64-linux").expect(&nixpkgs);
            assert_eq!(r.to_string(), format!("`nixpkgs = {nixpkgs:?}` {why}"));
            let fix = r.fix();
            assert!(!fix.contains("NixOS"), "{nixpkgs}: {fix}");
            match pinned {
                Some(form) => {
                    assert!(
                        fix.contains(&format!("nixpkgs = \"{form}\"")),
                        "{nixpkgs}: {fix}"
                    );
                    let filled = form.replace(COMMIT_PLACEHOLDER, REV);
                    assert!(is_commit_locked(&filled), "{filled}");
                }
                None => {
                    for form in ["`github:<owner>/", "`git+https://<host>/", "`git+ssh://"] {
                        assert!(fix.contains(form), "{nixpkgs}: {fix}");
                    }
                }
            }
        }

        // With `nixpkgs` pinned, nothing says to pin it.
        let nixpkgs = sha("github:o/r/REV");
        let foreign = ["(builtins.getFlake \"github:o/r/main\").x".to_owned()];
        for (packages, system, want) in [
            (&foreign[..], "x86_64-linux", "take packages from `pkgs`"),
            (&[], "x y", "set `system` to a nix system name"),
        ] {
            let fix = unlocked(&nixpkgs, packages, system).expect(want).fix();
            assert!(fix.contains(want), "{fix}");
            assert!(!fix.contains("commit"), "{fix}");
        }
    }

    #[test]
    fn the_ref_to_paste() {
        let at = |s: &str| s.replace("REV", REV);
        for (locked, want) in [
            ("github:o/r/REV?narHash=sha256-a%3D", Some("github:o/r/REV")),
            (
                "github:o/r/REV?dir=x&narHash=sha256-a%3D",
                Some("github:o/r/REV?dir=x"),
            ),
            ("github:o/r/REV", Some("github:o/r/REV")),
            (
                "git+https://h/r?ref=main&rev=REV",
                Some("git+https://h/r?ref=main&rev=REV"),
            ),
            ("https://h/x.tar.gz?narHash=sha256-a%3D", None),
            ("path:/x?lastModified=1&narHash=sha256-a%3D", None),
        ] {
            assert_eq!(pinned_ref(&at(locked)), want.map(at), "{locked}");
        }
    }
}
