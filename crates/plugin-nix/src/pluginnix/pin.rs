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

/// Why the output is not decided by the config alone, for a message; `None`
/// when every reference in it is locked.
pub(super) fn unlocked_reason(nixpkgs: &str, packages: &[String], system: &str) -> Option<String> {
    if !is_commit_locked(nixpkgs) {
        return Some(format!(
            "`nixpkgs = {nixpkgs:?}` does not name one full commit"
        ));
    }
    // Spliced into the expression inside quotes, which another character
    // could close.
    if system.is_empty()
        || !system
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Some(format!("`system = {system:?}` is not a plain system name"));
    }
    packages.iter().find_map(|p| {
        let word = FETCHERS.iter().find(|w| p.contains(**w))?;
        Some(format!(
            "`{word}` in the `packages` entry {p:?} can read a source that `nixpkgs` does not pin"
        ))
    })
}

/// Whether the flake reference `r` names exactly one full commit of one
/// repository, whatever machine reads it.
pub(super) fn is_commit_locked(r: &str) -> bool {
    let (base, query) = match r.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (r, None),
    };
    let (path_rev, git) = if let Some(rest) = base.strip_prefix("github:") {
        match rest.split('/').collect::<Vec<_>>().as_slice() {
            [owner, repo] if is_name(owner) && is_name(repo) => (None, false),
            [owner, repo, rev] if is_name(owner) && is_name(repo) => (Some(*rev), false),
            _ => return false,
        }
    } else if let Some(rest) = base
        .strip_prefix("git+https://")
        .or_else(|| base.strip_prefix("git+ssh://"))
    {
        let mut segments = rest.split('/');
        let shaped = segments.clone().count() >= 2 && segments.all(is_url_segment);
        if !shaped {
            return false;
        }
        (None, true)
    } else {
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
            "narHash" => is_nar_hash(value),
            "dir" => is_plain_value(value),
            "ref" | "shallow" | "submodules" => git && is_plain_value(value),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    match (path_rev, query_rev) {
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

/// The shape a pinned `nixpkgs` has, for a message written before nix resolved
/// anything: the author's own repository when `r` names a GitHub one.
pub(super) fn pinned_form(r: &str) -> String {
    let base = r.split_once('?').map_or(r, |(base, _)| base);
    let repo = base.strip_prefix("github:").and_then(|rest| {
        let mut segments = rest.split('/');
        match (segments.next(), segments.next()) {
            (Some(owner), Some(repo)) if is_name(owner) && is_name(repo) => Some((owner, repo)),
            _ => None,
        }
    });
    let (owner, repo) = repo.unwrap_or(("NixOS", "nixpkgs"));
    format!("github:{owner}/{repo}/{COMMIT_PLACEHOLDER}")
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
            unlocked_reason(
                &nixpkgs,
                &["pkgs.jq".to_owned(), package.to_owned()],
                system,
            )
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
        let r = unlocked_reason("github:o/r/main", &[], "x86_64-linux").expect("a branch");
        assert!(r.contains("github:o/r/main"), "{r}");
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
        for (r, want) in [
            ("github:o/r/main", "github:o/r/<40-digit commit>"),
            ("github:o/r?ref=main", "github:o/r/<40-digit commit>"),
            ("nixpkgs", "github:NixOS/nixpkgs/<40-digit commit>"),
            ("github:o", "github:NixOS/nixpkgs/<40-digit commit>"),
        ] {
            assert_eq!(pinned_form(r), want, "{r}");
        }
    }
}
