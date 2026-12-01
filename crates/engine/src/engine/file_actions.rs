//! File → actions on the engine (target annotations spec, "File → actions"
//! steps 1–4): where the file is, which package holds it, and its annotated
//! targets' `heph.source` entries. The rest — matching, the symbol scan,
//! substitution, sorting — is [`hannotations::actions::render`], pure.
//!
//! Like `heph query`, this builds nothing: it lists the package, `get`s only
//! the targets whose listed facts carry `heph.source` (or leave annotation
//! keys unknown), and never computes a def or a hash.

use crate::engine::Engine;
use crate::engine::discovery::Discovery;
use crate::engine::query::Candidate;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use futures::{StreamExt as _, TryFutureExt as _, TryStreamExt as _};
pub use hannotations::actions::LocatedFile;
use hannotations::actions::{FileActions, FileRef, PackageEntries, TargetEntries, Text};
use hannotations::{SOURCE_KEY, parse_source_entries};
use hmodel::htmatcher::{MatchResult, Matcher};
use hmodel::htpkg::PkgBuf;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The path is outside the workspace root, a symlink that points out of it
/// included. `heph inspect file` exits 1 on it.
#[derive(Debug, thiserror::Error)]
#[error("{} is outside the workspace root {}", path.display(), root.display())]
pub struct OutsideRootError {
    pub path: PathBuf,
    pub root: PathBuf,
}

/// `path` with `.` dropped and `..` popping a component, without touching
/// the filesystem.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The directory holding `rel` (`""` at the root).
fn parent_dir(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

impl Engine {
    /// Resolve `path` (relative to `cwd` unless absolute) to a file inside
    /// the workspace. The workspace-relative path keeps the path as written
    /// when it is lexically under the root, so a file under a symlinked
    /// subdirectory stays where the user sees it; whether it is inside is
    /// decided on the canonical path, so a symlink pointing out of the root
    /// is refused ([`OutsideRootError`]). A file that does not exist is
    /// refused unless `buffer_present` (the editor's unsaved buffer). A
    /// non-UTF-8 path is refused, naming it.
    pub fn locate_file(
        &self,
        cwd: &Path,
        path: &Path,
        buffer_present: bool,
    ) -> anyhow::Result<LocatedFile> {
        if path.to_str().is_none() {
            anyhow::bail!("{}: not a UTF-8 path", path.display());
        }
        let abs = lexical(&cwd.join(path));
        let root = self.root();
        let canon_root = root
            .canonicalize()
            .with_context(|| format!("resolving the workspace root {}", root.display()))?;
        let canon = match abs.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && buffer_present => {
                let (Some(dir), Some(name)) = (abs.parent(), abs.file_name()) else {
                    anyhow::bail!("{}: not a file", path.display());
                };
                dir.canonicalize()
                    .with_context(|| format!("resolving {}", dir.display()))?
                    .join(name)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                anyhow::bail!("{}: no such file", path.display());
            }
            Err(e) => {
                return Err(e).with_context(|| format!("resolving {}", path.display()));
            }
        };
        if !canon.starts_with(&canon_root) {
            return Err(OutsideRootError {
                path: path.to_path_buf(),
                root: root.to_path_buf(),
            }
            .into());
        }
        if canon.is_dir() {
            anyhow::bail!("{}: a directory, not a file", path.display());
        }
        let rel = abs
            .strip_prefix(root)
            .or_else(|_| abs.strip_prefix(&canon_root))
            .or_else(|_| canon.strip_prefix(&canon_root))
            .with_context(|| format!("{} under {}", canon.display(), canon_root.display()))?;
        let rel = rel
            .to_str()
            .with_context(|| format!("{}: not a UTF-8 path", path.display()))?;
        if rel.is_empty() {
            anyhow::bail!("{}: the workspace root, not a file", path.display());
        }
        Ok(LocatedFile {
            rel: rel.to_string(),
            path: canon,
        })
    }

    /// The package owning the workspace-relative `rel`, with its listing:
    /// walking up from the file's directory, the first package that lists at
    /// least one target. A directory that is no package, or a package that
    /// lists none (the buildfile provider lists every ancestor of a BUILD
    /// directory), is walked past. The walk stops at the owner: a glob never
    /// reaches into a nested child package, so a farther ancestor cannot
    /// match. `None` when no ancestor lists a target.
    ///
    /// One listing per directory walked; the owner's is returned, so it is
    /// not listed again.
    pub(crate) async fn owning_package(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        rel: &str,
    ) -> anyhow::Result<Option<(String, Vec<Candidate>)>> {
        let mut dir = parent_dir(rel);
        loop {
            let m = Matcher::Package(PkgBuf::from(dir));
            let candidates: Vec<Candidate> = Arc::clone(self)
                .listed_candidates(Arc::clone(rs), &m, Discovery::Complete)
                .try_collect()
                .await
                .with_context(|| format!("listing the targets of //{dir}"))?;
            if !candidates.is_empty() {
                return Ok(Some((dir.to_string(), candidates)));
            }
            if dir.is_empty() {
                return Ok(None);
            }
            dir = parent_dir(dir);
        }
    }

    /// Every target of `package` carrying `heph.source`, its entries checked
    /// one at a time. `get`s only the listed `candidates` whose facts carry
    /// the key, or leave annotation keys unknown (then `listed_facts` is
    /// false). Builds nothing.
    async fn package_entries(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        package: String,
        candidates: Vec<Candidate>,
    ) -> anyhow::Result<PackageEntries> {
        let key = Matcher::Annotation(SOURCE_KEY.to_string());
        let mut listed_facts = true;
        let mut fetch = Vec::new();
        for c in candidates {
            match key.matches_listed(&c.addr, &c.facts) {
                MatchResult::MatchYes => fetch.push(c.addr),
                MatchResult::MatchNo => {}
                MatchResult::MatchShrug => {
                    listed_facts = false;
                    fetch.push(c.addr);
                }
            }
        }
        // Bounded as the query walk's spec resolutions are: a package of
        // thousands of targets with unknown facts must not put every `get` in
        // flight at once. Unordered: the targets are sorted below.
        let specs: Vec<_> = futures::stream::iter(fetch.into_iter().map(|addr| {
            let name = addr.format();
            Arc::clone(&self)
                .resolve_candidate_spec(Arc::clone(&rs), None, addr)
                .map_ok(move |spec| (name, spec))
        }))
        .buffer_unordered(crate::engine::fanout::discovery_concurrency())
        .try_collect()
        .await?;
        let mut targets: Vec<TargetEntries> = specs
            .into_iter()
            .filter_map(|(addr, spec)| {
                let value = spec?.annotations.get(SOURCE_KEY)?.clone();
                Some(TargetEntries {
                    addr,
                    entries: parse_source_entries(&value)
                        .into_iter()
                        .map(|r| r.map_err(|e| format!("{e:#}")))
                        .collect(),
                })
            })
            .collect();
        targets.sort_by(|a, b| a.addr.cmp(&b.addr));
        Ok(PackageEntries {
            package,
            listed_facts,
            targets,
        })
    }

    /// The entries of the package owning the workspace-relative file `rel`
    /// ([`Self::locate_file`]'s `rel`), `None` when no ancestor lists a
    /// target: steps 2–4 of [`Self::file_actions`], the unit the LSP caches
    /// per package. Lists the file's ancestor packages up to the owner and
    /// `get`s only its annotated targets. Builds nothing.
    pub async fn file_package_entries(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        rel: &str,
    ) -> anyhow::Result<Option<PackageEntries>> {
        match self.owning_package(&rs, rel).await? {
            Some((package, candidates)) => {
                Ok(Some(self.package_entries(rs, package, candidates).await?))
            }
            None => Ok(None),
        }
    }

    /// The actions `path` gets: `heph inspect file` (no `buffer`: the file on
    /// disk is scanned) and the LSP (`buffer`: the open text). Builds
    /// nothing. Fails on a path outside the root ([`OutsideRootError`]), on
    /// a file that is neither on disk nor in a buffer, and when the file
    /// cannot be read for a scan.
    pub async fn file_actions(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        cwd: &Path,
        path: &Path,
        buffer: Option<&[u8]>,
    ) -> anyhow::Result<FileActions> {
        let file = self.locate_file(cwd, path, buffer.is_some())?;
        let workspace = self
            .root()
            .to_str()
            .with_context(|| format!("{}: not a UTF-8 path", self.root().display()))?
            .to_string();
        let entries = Arc::clone(&self)
            .file_package_entries(rs, &file.rel)
            .await?;
        let text = match buffer {
            Some(b) => Text::Buffer(b),
            None => Text::Disk(&file.path),
        };
        hannotations::actions::render(
            &FileRef {
                workspace: &workspace,
                path: &file.rel,
            },
            entries.as_ref(),
            text,
        )
        .with_context(|| format!("the actions of {}", file.rel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_drops_dots() {
        assert_eq!(lexical(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(lexical(Path::new("/a/b/../../..")), PathBuf::from("/"));
    }

    #[test]
    fn parent_dirs() {
        assert_eq!(parent_dir("a/b/c.go"), "a/b");
        assert_eq!(parent_dir("c.go"), "");
        assert_eq!(parent_dir("a"), "");
    }

    /// A package whose listing leaves annotation keys unknown has every
    /// target fetched, and no more of those `get`s are in flight at once than
    /// the discovery bound, however many targets the package holds.
    #[tokio::test]
    async fn package_entries_bounds_its_gets() -> anyhow::Result<()> {
        use crate::engine::Config;
        use crate::engine::fanout::discovery_concurrency;
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use hbuiltins::pluginstatictarget::Target;

        let bound = discovery_concurrency();
        let count = bound.saturating_mul(3);
        let targets = (0..count)
            .map(|i| Target {
                addr: format!("//pkg:t{i}"),
                driver: "exec".to_string(),
                run: Some("true".to_string()),
                ..Default::default()
            })
            .collect();
        let provider = FaultProvider::new(
            targets,
            Faults {
                facts_unknown: true,
                slow_get: Some(std::time::Duration::from_millis(20)),
                ..Default::default()
            },
        )?;
        let gets = provider.gets();

        let root = hcore::fsutil::tempdir()?;
        std::fs::create_dir(root.path().join("pkg"))?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let fa = Arc::clone(&engine)
            .file_actions(rs, root.path(), Path::new("pkg/f.txt"), Some(b""))
            .await?;
        assert!(fa.rows.is_empty());
        assert_eq!(gets.addrs().len(), count, "every target fetched");
        let max = gets.max_in_flight();
        assert!(
            (2..=bound).contains(&max),
            "{max} gets in flight at once, bound {bound}"
        );
        Ok(())
    }
}
