//! Anonymous repository fingerprint.
//!
//! A stable, repo-level identifier that lets PostHog group events by *project*
//! without learning which project it is. Two clones of the same repository
//! produce the same fingerprint, whatever the machine, the name or the host. It
//! is derived from the repository's **root commit** (the initial commit, which
//! has no parent). Different repos almost never share a root commit.
//!
//! The root commit hash is itself hashed (SHA-256) before it leaves the machine,
//! so the fingerprint is opaque: it cannot be reversed to look up the actual
//! commit/repo, while still being deterministic across clones.
//!
//! Sources for the root commit, in order:
//! 1. Local git: `git rev-list --max-parents=0 HEAD`.
//! 2. The GitHub REST API, on a shallow clone whose history does not reach the
//!    root (the default depth-1 GitHub Actions checkout). Only on GitHub Actions,
//!    with a token present. Ask for one commit, starting from `GITHUB_SHA`/HEAD
//!    so that the walk follows HEAD's ancestry, as local git does. The `Link`
//!    header gives the last page, and the first commit there is the root. In a
//!    repo with one root, this is the root SHA that a full clone finds, so the
//!    fingerprint is identical to one computed locally.
//!
//! Everything here is best-effort. With no git, no repo, no token, a failed API
//! call or an unreadable cache, the result is `None` and the event has no
//! fingerprint. API failures are logged at `trace`.
//!
//! The work never runs on the exit path. At startup, [`prewarm`] computes and
//! caches the fingerprint on a detached thread. The exit path ([`cached`]) only
//! reads the cache. While the cache is empty, events have no fingerprint.
//!
//! Caching (under the config dir, keyed by the working directory):
//! - A success is cached forever, so the work (an O(history) git walk or two API
//!   requests) runs at most once per checkout.
//! - A *failure* is cached too, with a timestamp and a [`NEGATIVE_TTL`].
//!   Otherwise every startup would repeat the cost, in a huge monorepo whose root
//!   walk keeps hitting [`GIT_TIMEOUT`], or after a transient API failure. The
//!   entry expires, so that a later full fetch or a fixed token takes effect.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Time limit for one git subprocess. On a very large monorepo the root walk can
/// be slow, and it must not block the thread of [`prewarm`] indefinitely.
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Time limit for each GitHub API request, so an endpoint that does not answer
/// cannot block the thread of [`prewarm`].
const API_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a cached *failure* prevents a new computation. A repo whose root walk
/// keeps timing out (or whose API call keeps failing) does not repeat it every
/// run, and a later full fetch still takes effect within a day.
const NEGATIVE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Default GitHub REST API host (overridden by `GITHUB_API_URL`, e.g. on GHES).
const API_DEFAULT: &str = "https://api.github.com";

/// Read-only lookup for the exit path: the cached fingerprint if one was already
/// computed (by a prior run or this run's [`prewarm`]). Never runs git, uses the
/// network or waits for [`prewarm`]. `None` when nothing is cached yet.
pub fn cached(config_dir: &Path) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    match read_cache(&cache_path_for(config_dir, &cwd), now_ms()) {
        Cached::Hit(value) => Some(value),
        Cached::FreshMiss | Cached::Stale | Cached::Absent => None,
    }
}

/// Compute the fingerprint for the process's working directory and cache it.
/// Call it on a separate thread at startup, so the exit path only reads the
/// cache. A cached result makes it one file read. Falls back to the GitHub API
/// (see [`github_root_commit`]) only when local git cannot reach the root.
pub fn prewarm(config_dir: &Path) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let _ = fingerprint_in(config_dir, &cwd, github_root_commit, now_ms());
}

/// [`prewarm`] over an explicit working directory, GitHub API fallback and
/// current time, so tests can choose them without global state. The fallback is
/// called only when local git fails.
fn fingerprint_in(
    config_dir: &Path,
    work_dir: &Path,
    gh_root: impl FnOnce() -> Option<String>,
    now: u64,
) -> Option<String> {
    let cache_path = cache_path_for(config_dir, work_dir);

    match read_cache(&cache_path, now) {
        Cached::Hit(value) => return Some(value),
        Cached::FreshMiss => return None,
        Cached::Stale | Cached::Absent => {}
    }

    let computed = compute(work_dir, gh_root);
    write_cache(&cache_path, computed.as_deref(), now);
    computed
}

/// Compute the fingerprint from scratch: hash the root commit id(s) from local
/// git, or from the GitHub API fallback when local git cannot reach them.
fn compute(work_dir: &Path, gh_root: impl FnOnce() -> Option<String>) -> Option<String> {
    let root = root_commit(work_dir).or_else(gh_root)?;
    Some(hex::encode(Sha256::digest(root.as_bytes())))
}

/// The cache file for a working directory: `<config_dir>/repo-fingerprints/<h>`,
/// where `h` is a hash of the directory path (so distinct checkouts don't
/// collide and the path itself isn't stored).
fn cache_path_for(config_dir: &Path, work_dir: &Path) -> PathBuf {
    config_dir
        .join("repo-fingerprints")
        .join(hex::encode(Sha256::digest(
            work_dir.as_os_str().as_encoded_bytes(),
        )))
}

/// Outcome of consulting the on-disk cache.
enum Cached {
    /// A previously computed fingerprint.
    Hit(String),
    /// A failure still within [`NEGATIVE_TTL`]: do not recompute.
    FreshMiss,
    /// A failure older than [`NEGATIVE_TTL`]: recompute.
    Stale,
    /// No (or unreadable) cache entry.
    Absent,
}

/// Parse the cache file. Two record shapes, tab-separated:
/// - `ok\t<value>`: a computed fingerprint.
/// - `none\t<unix_ms>`: a failure, with its time so that it can expire.
fn read_cache(path: &Path, now: u64) -> Cached {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Cached::Absent;
    };
    let line = raw.trim();
    if let Some(value) = line.strip_prefix("ok\t") {
        let value = value.trim();
        return if value.is_empty() {
            Cached::Absent
        } else {
            Cached::Hit(value.to_string())
        };
    }
    if let Some(ts) = line.strip_prefix("none\t") {
        return match ts.trim().parse::<u64>() {
            Ok(stamped) if now.saturating_sub(stamped) < NEGATIVE_TTL.as_millis() as u64 => {
                Cached::FreshMiss
            }
            Ok(_) => Cached::Stale,
            Err(_) => Cached::Absent,
        };
    }
    Cached::Absent
}

/// Persist the outcome of the computation. Best-effort: after a failure here, the
/// next [`prewarm`] computes it again.
fn write_cache(path: &Path, value: Option<&str>, now: u64) {
    let body = match value {
        Some(v) => format!("ok\t{v}"),
        None => format!("none\t{now}"),
    };
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
    {
        drop(std::fs::write(path, body));
    }
}

/// The repository's root commit id(s): the output of
/// `git rev-list --max-parents=0 HEAD`, sorted and joined. A repo can have
/// several roots from merged histories, and sorting makes the value independent
/// of the order in which git lists them.
///
/// A default `actions/checkout` is a depth-1 clone, where git reports the grafted
/// boundary commit as a root. Those grafts (listed in `.git/shallow`) are
/// filtered out. A shallow clone thus yields the true root only when its history
/// reaches it. Otherwise the result is `None`, and the caller falls back to the
/// GitHub API.
fn root_commit(work_dir: &Path) -> Option<String> {
    let out = git(work_dir, &["rev-list", "--max-parents=0", "HEAD"])?;
    let mut roots: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    if is_shallow(work_dir) {
        let grafts = shallow_grafts(work_dir);
        roots.retain(|r| !grafts.iter().any(|g| g == r));
    }

    if roots.is_empty() {
        return None;
    }
    roots.sort_unstable();
    Some(roots.join("\n"))
}

/// Whether this is a shallow clone (`git rev-parse --is-shallow-repository`).
fn is_shallow(work_dir: &Path) -> bool {
    git(work_dir, &["rev-parse", "--is-shallow-repository"])
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

/// The grafted boundary commits of a shallow clone: the lines of `.git/shallow`.
/// These are commits whose parents were omitted, so they falsely report zero
/// parents and must not be mistaken for the true root.
fn shallow_grafts(work_dir: &Path) -> Vec<String> {
    let Some(path) = git(work_dir, &["rev-parse", "--git-path", "shallow"]) else {
        return Vec::new();
    };
    let path = Path::new(path.trim());
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        work_dir.join(path)
    };
    std::fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Run `git <args>` in `work_dir`, returning trimmed stdout on a clean exit, or
/// `None` on any failure (git missing, non-repo, non-zero exit, timeout).
fn git(work_dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hproc::descriptors::pass_only_stdio(&mut cmd);
    let mut child = cmd.spawn().ok()?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) => {
                if started.elapsed() >= GIT_TIMEOUT {
                    drop(child.kill());
                    drop(child.wait());
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }

    use std::io::Read;
    let mut stdout = child.stdout.take()?;
    let mut buf = String::new();
    stdout.read_to_string(&mut buf).ok()?;
    Some(buf.trim().to_string())
}

/// The repository's root commit SHA via the GitHub REST API: the fallback for a
/// shallow clone on CI. Returns `None` unless heph runs in GitHub Actions with a
/// token and a known `owner/repo`. A failed request is logged at `trace` and
/// also gives `None`.
///
/// Two requests: GET one commit (starting from `GITHUB_SHA`/HEAD when known), read
/// the `Link` header's `rel="last"` URL (the oldest commit's page), then GET that
/// and read its SHA. A repo with a single page (≤1 commit) has no `Link` header,
/// so the first response already holds it.
fn github_root_commit() -> Option<String> {
    if std::env::var("GITHUB_ACTIONS").ok().as_deref() != Some("true") {
        return None;
    }
    let token = nonempty_env("GITHUB_TOKEN")?;
    let repo = nonempty_env("GITHUB_REPOSITORY")?; // "owner/name"
    let api = nonempty_env("GITHUB_API_URL").unwrap_or_else(|| API_DEFAULT.to_string());
    // Walk HEAD's own ancestry (so the root matches local `rev-list HEAD`), not
    // the default branch's. `GITHUB_SHA` is the checked-out commit. Without it,
    // the API uses the default branch.
    let head = nonempty_env("GITHUB_SHA");

    // reqwest::blocking starts its own runtime, which is not allowed on a thread
    // of an async runtime. This runs on the thread of `prewarm`, so it is safe.
    let client = match reqwest::blocking::Client::builder()
        .timeout(API_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::trace!(error = %e, "telemetry: github api client build failed");
            return None;
        }
    };

    root_via_api(
        |url| gh_get(&client, url, &token),
        &api,
        &repo,
        head.as_deref(),
    )
}

/// A trimmed, non-empty env var, or `None`.
fn nonempty_env(name: &str) -> Option<String> {
    let v = std::env::var(name).ok()?;
    let v = v.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// The parts of an HTTP response that the lookup reads.
struct HttpResp {
    link: Option<String>,
    body: String,
}

/// The two requests of [`github_root_commit`] over an injected fetcher (so the
/// pagination/JSON logic is testable without the network). When `head` is set,
/// the listing starts from it (HEAD's ancestry) instead of the default branch.
fn root_via_api(
    fetch: impl Fn(&str) -> Option<HttpResp>,
    api: &str,
    repo: &str,
    head: Option<&str>,
) -> Option<String> {
    let mut first_url = format!(
        "{}/repos/{}/commits?per_page=1",
        api.trim_end_matches('/'),
        repo
    );
    if let Some(head) = head {
        first_url.push_str("&sha=");
        first_url.push_str(head);
    }
    let first = fetch(&first_url)?;
    let body = match first.link.as_deref().and_then(parse_rel_last) {
        // The single commit of the last page is the root.
        Some(last) => fetch(&last)?.body,
        // No pagination means at most one commit, so the first page holds it.
        None => first.body,
    };
    first_sha(&body)
}

/// Perform one authenticated GitHub API GET. Logs failures at `trace`.
fn gh_get(client: &reqwest::blocking::Client, url: &str, token: &str) -> Option<HttpResp> {
    let resp = match client
        .get(url)
        .header(reqwest::header::USER_AGENT, "heph-telemetry")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .bearer_auth(token)
        .send()
    {
        Ok(r) => r,
        Err(e) => {
            tracing::trace!(error = %e, url, "telemetry: github api request failed");
            return None;
        }
    };
    if !resp.status().is_success() {
        tracing::trace!(status = %resp.status(), url, "telemetry: github api non-success");
        return None;
    }
    let link = resp
        .headers()
        .get(reqwest::header::LINK)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match resp.text() {
        Ok(body) => Some(HttpResp { link, body }),
        Err(e) => {
            tracing::trace!(error = %e, "telemetry: github api body read failed");
            None
        }
    }
}

/// Extract the `rel="last"` URL from a GitHub `Link` header, if present.
fn parse_rel_last(link: &str) -> Option<String> {
    link.split(',')
        .map(str::trim)
        .find(|part| part.contains("rel=\"last\""))
        .and_then(|part| {
            let after = part.split_once('<')?.1;
            let url = after.split_once('>')?.0;
            Some(url.to_string())
        })
}

/// The `sha` of the first commit in a GitHub commits-list JSON body.
fn first_sha(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let sha = v.as_array()?.first()?.get("sha")?.as_str()?;
    if sha.is_empty() {
        None
    } else {
        Some(sha.to_string())
    }
}

/// Current wall-clock time in unix milliseconds, for the negative cache entries.
fn now_ms() -> u64 {
    hcore::events::now_unix_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    /// Init a repo at `dir` with `n` commits on a fixed branch name.
    fn init_repo(dir: &Path, n: usize) {
        run(dir, &["init", "-q", "-b", "main"]);
        for i in 0..n {
            std::fs::write(dir.join(format!("f{i}")), format!("{i}")).unwrap();
            run(dir, &["add", "."]);
            run(dir, &["commit", "-q", "-m", &format!("c{i}")]);
        }
    }

    const T0: u64 = 1_000_000_000_000;

    /// A GitHub API fallback that finds no root.
    fn no_gh() -> Option<String> {
        None
    }

    #[test]
    fn fingerprint_is_stable_and_hashed() {
        let cfg = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path(), 3);

        let fp = fingerprint_in(cfg.path(), repo.path(), no_gh, T0).expect("fingerprint");
        // SHA-256 hex is 64 chars, and is *not* the raw 40-char commit hash.
        assert_eq!(fp.len(), 64);

        // Same answer on a repeat call, which reads the cache.
        let again = fingerprint_in(cfg.path(), repo.path(), no_gh, T0).expect("fingerprint");
        assert_eq!(fp, again);
    }

    #[test]
    fn two_clones_share_a_fingerprint() {
        // The same root commit gives the same fingerprint, whatever the path or
        // the name of the clone.
        let cfg = tempfile::tempdir().unwrap();
        let origin = tempfile::tempdir().unwrap();
        init_repo(origin.path(), 2);

        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        run(
            a.path(),
            &["clone", "-q", origin.path().to_str().unwrap(), "."],
        );
        run(
            b.path(),
            &["clone", "-q", origin.path().to_str().unwrap(), "."],
        );

        let fa = fingerprint_in(cfg.path(), a.path(), no_gh, T0).expect("a");
        let fb = fingerprint_in(cfg.path(), b.path(), no_gh, T0).expect("b");
        assert_eq!(fa, fb);
    }

    #[test]
    fn cache_short_circuits_git() {
        let cfg = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path(), 1);

        let fp = fingerprint_in(cfg.path(), repo.path(), no_gh, T0).expect("fingerprint");
        // Delete the repo, so that a new computation would fail. The cache (keyed
        // by work dir) must still return the original value.
        std::fs::remove_dir_all(repo.path().join(".git")).unwrap();
        let cached = fingerprint_in(cfg.path(), repo.path(), no_gh, T0).expect("cached");
        assert_eq!(fp, cached);
    }

    #[test]
    fn non_repo_yields_none() {
        let cfg = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        assert!(fingerprint_in(cfg.path(), plain.path(), no_gh, T0).is_none());
    }

    #[test]
    fn shallow_clone_without_root_yields_none() {
        // A depth-1 clone (the GitHub Actions default) can't reach the root: the
        // grafted boundary commit must not be reported, and with no API fallback
        // there is nothing to report.
        let cfg = tempfile::tempdir().unwrap();
        let origin = tempfile::tempdir().unwrap();
        init_repo(origin.path(), 5);

        let shallow = tempfile::tempdir().unwrap();
        // `--no-local` forces the real (graft-creating) shallow transport.
        run(
            shallow.path(),
            &[
                "clone",
                "-q",
                "--depth=1",
                "--no-local",
                &format!("file://{}", origin.path().display()),
                ".",
            ],
        );

        assert!(is_shallow(shallow.path()), "expected a shallow clone");
        assert!(fingerprint_in(cfg.path(), shallow.path(), no_gh, T0).is_none());
    }

    #[test]
    fn github_api_root_used_when_local_git_fails() {
        // Local git finds no root, so the API fallback supplies the root SHA. It
        // is hashed in the same way as a root from local git.
        let cfg = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap(); // not a repo
        let api_sha = "e83c5163316f89bfbde7d9ab23ca2e25604af290";

        let fp = fingerprint_in(cfg.path(), plain.path(), || Some(api_sha.to_string()), T0)
            .expect("api fallback");
        assert_eq!(fp, hex::encode(Sha256::digest(api_sha.as_bytes())));
    }

    #[test]
    fn local_root_wins_and_skips_github() {
        // A real local root takes precedence; the API fallback must not run.
        let cfg = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path(), 1);

        let called = Cell::new(false);
        let fp = fingerprint_in(
            cfg.path(),
            repo.path(),
            || {
                called.set(true);
                Some("unused".to_string())
            },
            T0,
        )
        .expect("local root");
        assert!(!called.get(), "github fallback should not be consulted");
        assert_eq!(fp.len(), 64);
    }

    #[test]
    fn negative_cache_skips_then_expires() {
        let cfg = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path(), 1);
        let cache = cache_path_for(cfg.path(), repo.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();

        // A *fresh* negative entry prevents the computation, although the repo
        // has a root.
        std::fs::write(&cache, format!("none\t{T0}")).unwrap();
        assert!(fingerprint_in(cfg.path(), repo.path(), no_gh, T0).is_none());

        // Past the TTL the entry is stale, so the value is computed.
        let later = T0 + NEGATIVE_TTL.as_millis() as u64 + 1;
        let fp = fingerprint_in(cfg.path(), repo.path(), no_gh, later).expect("recomputed");
        assert_eq!(fp.len(), 64);
    }

    #[test]
    fn read_only_lookup_is_cold_until_warmed() {
        // The exit path (`cached`) only reads; computation happens in `prewarm`.
        let cfg = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path(), 1);
        let path = cache_path_for(cfg.path(), repo.path());

        // Nothing is computed yet, so the read-only lookup misses.
        assert!(matches!(read_cache(&path, T0), Cached::Absent));

        // Compute it as `prewarm` does, then the read-only lookup hits.
        fingerprint_in(cfg.path(), repo.path(), no_gh, T0).expect("warm");
        assert!(matches!(read_cache(&path, T0), Cached::Hit(_)));
    }

    #[test]
    fn failure_is_negatively_cached() {
        let cfg = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        assert!(fingerprint_in(cfg.path(), plain.path(), no_gh, T0).is_none());

        // The failure is recorded, so a very large repo that keeps timing out
        // does not repeat the walk every run.
        let cache = cache_path_for(cfg.path(), plain.path());
        let body = std::fs::read_to_string(&cache).expect("negative entry written");
        assert!(body.starts_with("none\t"), "got: {body}");
    }

    #[test]
    fn parse_rel_last_extracts_last_url() {
        let header = "<https://api.github.com/repositories/123/commits?per_page=1&page=2>; \
             rel=\"next\", \
             <https://api.github.com/repositories/123/commits?per_page=1&page=845>; rel=\"last\"";
        assert_eq!(
            parse_rel_last(header).as_deref(),
            Some("https://api.github.com/repositories/123/commits?per_page=1&page=845")
        );
        // A single page has no `last` relation.
        assert!(parse_rel_last("<https://x/y>; rel=\"self\"").is_none());
    }

    #[test]
    fn first_sha_reads_array_head() {
        assert_eq!(
            first_sha(r#"[{"sha":"abc123","commit":{}}]"#).as_deref(),
            Some("abc123")
        );
        assert!(first_sha("[]").is_none());
        assert!(first_sha("not json").is_none());
    }

    #[test]
    fn root_via_api_jumps_to_last_page() {
        // Several pages: the first response has a `last` link, and the body of the
        // second response holds the root commit.
        let last_url = "https://api.test/repositories/9/commits?per_page=1&page=42";
        let fetch = |url: &str| {
            if url.ends_with("/repos/o/r/commits?per_page=1") {
                Some(HttpResp {
                    link: Some(format!("<{last_url}>; rel=\"last\"")),
                    body: r#"[{"sha":"newest"}]"#.to_string(),
                })
            } else if url == last_url {
                Some(HttpResp {
                    link: None,
                    body: r#"[{"sha":"rootsha"}]"#.to_string(),
                })
            } else {
                None
            }
        };
        assert_eq!(
            root_via_api(fetch, "https://api.test", "o/r", None).as_deref(),
            Some("rootsha")
        );
    }

    #[test]
    fn root_via_api_single_page_uses_first_body() {
        // One-commit repo: no `Link` header, so the first response is the root.
        let fetch = |_url: &str| {
            Some(HttpResp {
                link: None,
                body: r#"[{"sha":"only"}]"#.to_string(),
            })
        };
        assert_eq!(
            root_via_api(fetch, "https://api.test", "o/r", None).as_deref(),
            Some("only")
        );
    }

    #[test]
    fn root_via_api_pins_to_head_sha() {
        // A HEAD ref is passed to the listing as `&sha=`, so the walk follows
        // HEAD's ancestry rather than the default branch.
        let seen = Cell::new(false);
        let fetch = |url: &str| {
            if url.contains("&sha=headref") {
                seen.set(true);
            }
            Some(HttpResp {
                link: None,
                body: r#"[{"sha":"root"}]"#.to_string(),
            })
        };
        assert_eq!(
            root_via_api(fetch, "https://api.test", "o/r", Some("headref")).as_deref(),
            Some("root")
        );
        assert!(seen.get(), "request must pin to the HEAD sha");
    }
}
