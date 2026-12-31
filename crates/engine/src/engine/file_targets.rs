//! [`Engine::file_targets`]: the targets attached to one file, and where.
//!
//! One function serves `heph inspect file`, `heph/fileTargets` and codeLens,
//! so the CLI and the editor cannot disagree on the same bytes:
//!
//! 1. **Owners**: the file's directory and each ancestor up to the root,
//!    never a sibling, each listed through every provider.
//! 2. **Candidates**: a listed `attach_hint` that does not match the file is
//!    trusted and costs no `get`. An unknown hint falls back to `get`, at most
//!    [`MAX_UNKNOWN_GETS`] per call.
//! 3. **Metas**: each candidate's `get`.
//! 4. **Scan**: the file's bytes through every applicable pattern, once, by
//!    the engine's one [`hattach::Scanner`]. Nothing else scans files.
//! 5. **Rows**: each entry's rows, binds merged into the listed address,
//!    sorted and deduplicated, then filtered by line. The line filter only
//!    changes what is shown.
//! 6. **Failures**: a failing `list` or `get` gives partial rows and a typed
//!    [`Skipped`]. A cancellation is an error.

use crate::engine::Engine;
use crate::engine::discovery::{is_cancellation, provider_of};
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::error::CancelledError;
use crate::engine::query::{merge_listings, skip_unresolvable};
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use futures::StreamExt as _;
use hattach::{Applied, At, EntryGlobs, Row, ScanSkip, TargetMeta};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::ListedFacts;
use hmodel::htpkg::PkgBuf;
use rustc_hash::FxHashMap;
use std::hash::{Hash as _, Hasher as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The most candidates with an unknown `attach_hint` one call resolves; the
/// rest are skipped as `facts_unknown_cap`.
pub const MAX_UNKNOWN_GETS: usize = 256;

/// The most rows one call builds, over every target: as many as one scan may
/// match ([`hattach::MAX_MATCHES`]). The scan caps each pattern's matches, not
/// their sum over the targets that share them. The rest are skipped as
/// `rows_truncated`.
pub const MAX_ROWS: usize = hattach::MAX_MATCHES;

/// How many owner packages [`FileTargetsCache`] keeps.
pub const CACHE_PACKAGES: usize = 256;

/// The entrypoint probe of a family gives this value to each param that the
/// family's first row leaves unbound, such as the port of a debug lens. A
/// value cannot change whether a target is an entrypoint, and this one is
/// valid for any param.
const PROBE_PLACEHOLDER: &str = "0";

/// What [`Engine::file_targets`] found for one file.
#[derive(Debug, Clone)]
pub struct FileTargets {
    /// The file's on-disk path relative to the root: a client path that
    /// differs in case resolves to the directory entry's spelling.
    pub file: String,
    /// The line the rows were filtered by, as asked.
    pub line: Option<u32>,
    /// Sorted by `(line, addr)`, deduplicated by `(addr, line)`.
    pub rows: Vec<Row>,
    pub skipped: Vec<Skipped>,
    /// How many targets in the owner packages have attach entries, attached
    /// to this file or not: what an empty result's one-line summary counts.
    /// A target whose listing gave its attach hint counts by that hint,
    /// unless its `get` answered that it does not exist. One whose `get`
    /// failed still counts. A target listed without a hint counts when its
    /// `get` shows entries.
    pub with_entries: usize,
    /// With `explain`: why each target did or did not attach.
    pub explain: Option<Explain>,
}

/// Why the result has fewer rows than it could have. A reason's
/// [`code`](Skipped::code) is the stable string clients show.
#[derive(Debug, Clone)]
pub enum Skipped {
    /// A provider's `list` (or probe) of an owner package failed: its
    /// targets are missing from the rows.
    ListFailed {
        package: PkgBuf,
        provider: String,
        error: Arc<anyhow::Error>,
    },
    /// A candidate's `get`, or its def for the entrypoint flag, failed.
    GetFailed {
        addr: Addr,
        error: Arc<anyhow::Error>,
    },
    /// A candidate with an unknown `attach_hint` past [`MAX_UNKNOWN_GETS`].
    FactsUnknownCap { addr: Addr, cap: usize },
    /// The scan placed fewer rows: for one target's entry (`addr`), or for
    /// the whole file (`None`).
    Scan { addr: Option<Addr>, skip: ScanSkip },
    /// More than [`MAX_ROWS`] rows over every target; the first `kept`, in
    /// scan order, are built.
    RowsTruncated { kept: usize },
}

impl Skipped {
    /// The stable reason code (`--json`'s `skipped[].reason`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::ListFailed { .. } => "list_failed",
            Self::GetFailed { .. } => "get_failed",
            Self::FactsUnknownCap { .. } => "facts_unknown_cap",
            Self::RowsTruncated { .. } => "rows_truncated",
            Self::Scan { skip, .. } => skip.code(),
        }
    }
}

/// `--explain`: the owners consulted, each target with attach entries and
/// why it did or did not attach, and each pattern's match count.
#[derive(Debug, Clone, Default)]
pub struct Explain {
    /// The file's package first, then each ancestor up to the root.
    pub owners: Vec<PkgBuf>,
    pub targets: Vec<ExplainTarget>,
    /// Every pattern scanned, with its matches in this file.
    pub patterns: Vec<PatternCount>,
    /// The entries whose names are not UTF-8, in the directory where the
    /// file's name was looked up. They are root-relative and sorted, with each
    /// invalid byte as `\xNN`. No client can name such a file, so nothing
    /// attaches to it.
    pub non_utf8_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ExplainTarget {
    /// The listed address.
    pub addr: Addr,
    pub reason: ExplainReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainReason {
    /// Attached, with this many rows (before the line filter).
    Attached { rows: usize },
    /// No entry's glob (or the listed hint) matches the file.
    GlobNoMatch,
    /// Entries apply, and their patterns matched nothing.
    PatternZeroMatches,
    /// Resolved through `get` (its hint was unknown): it has no entries.
    NoAttachEntries,
    /// Not resolved: past the unknown-hint cap.
    FactsUnknownCap,
    /// Its `get` or def failed (see `skipped`).
    GetFailed,
    /// Listed, and its `get` (or, for a family, its first row's) answered
    /// that it does not exist: a listing is a candidate set.
    NotFound,
}

impl ExplainReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::Attached { .. } => "attached",
            Self::GlobNoMatch => "glob_no_match",
            Self::PatternZeroMatches => "pattern_zero_matches",
            Self::NoAttachEntries => "no_attach_entries",
            Self::FactsUnknownCap => "facts_unknown_cap",
            Self::GetFailed => "get_failed",
            Self::NotFound => "not_found",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PatternCount {
    pub pattern: Arc<str>,
    pub matches: u32,
}

/// A path [`Engine::file_targets`] refuses before resolving anything.
#[derive(Debug, Clone, thiserror::Error)]
pub enum FileTargetsRefused {
    #[error("{path}: outside the workspace root")]
    OutsideRoot { path: String },
    #[error("{path}: a directory, not a file")]
    Directory { path: String },
    #[error("{path}: no such file")]
    Missing { path: String },
}

impl Engine {
    /// The attach scanner's counters. [`hattach::ScanCounters::requests`], how
    /// many scans were asked for, shows whether anything else scans files.
    pub fn scan_counters(&self) -> &Arc<hattach::ScanCounters> {
        self.scanner.counters()
    }

    /// Replace the scanner with one counting into `counters`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_scan_counters(&mut self, counters: Arc<hattach::ScanCounters>) {
        self.scanner = hattach::Scanner::new(hattach::ScannerConfig::default(), counters);
    }

    /// Drop `pkg`'s cached listing, metas and entrypoint flags, and discard
    /// any fill of it already in flight. The LSP calls it on a save or a
    /// watched change.
    pub fn invalidate_package(&self, pkg: &PkgBuf) {
        self.file_targets_cache.invalidate_package(pkg);
    }

    /// [`Engine::invalidate_package`] for every package.
    pub fn invalidate_all_packages(&self) {
        self.file_targets_cache.invalidate_all();
    }

    /// Invalidate what a change to the root-relative file `rel` affects: every
    /// package for the config file, which can change any package's targets,
    /// else the package of its directory.
    ///
    /// Only a provider knows which of its other files can change every
    /// package (e.g. a module that a buildfile loads). For such a file, the
    /// caller also calls [`Engine::invalidate_all_packages`].
    pub fn invalidate_changed(&self, rel: &str) {
        let name = rel.rsplit_once('/').map_or(rel, |(_, n)| n);
        if name == hconfig::CONFIG_FILE_NAME || name == hconfig::CONFIG_FILE_NAME_LEGACY {
            self.invalidate_all_packages();
        } else {
            let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
            self.invalidate_package(&PkgBuf::from(dir));
        }
    }

    /// The targets attached to `file` (root-relative), read from `text` when
    /// given (an unsaved buffer) or from disk, filtered to the rows `line`
    /// holds. See the module docs.
    pub async fn file_targets(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        file: &str,
        text: Option<Arc<[u8]>>,
        line: Option<u32>,
        explain: bool,
    ) -> anyhow::Result<FileTargets> {
        let comps = client_components(file)?;
        let root = self.cfg.root.clone();
        let on_disk = hcore::blocking::run(move || resolve_on_disk(&root, &comps, explain)).await;
        let file = on_disk.rel;
        let non_utf8_names = on_disk.non_utf8;
        match on_disk.kind {
            Kind::Dir => return Err(FileTargetsRefused::Directory { path: file }.into()),
            Kind::Missing if text.is_none() => {
                return Err(FileTargetsRefused::Missing { path: file }.into());
            }
            Kind::File | Kind::Missing => {}
        }
        let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
        let owners: Vec<PkgBuf> = PkgBuf::from(dir).parent_packages().collect();
        live(&rs)?;

        let mut out = Out::new(explain);

        // 1. Owners.
        let listings = futures::future::join_all(
            owners
                .iter()
                .map(|pkg| Arc::clone(&self).owner_entry(&rs, pkg)),
        )
        .await;
        let mut entries = Vec::with_capacity(owners.len());
        for (pkg, res) in owners.iter().zip(listings) {
            let (entry, skips) = res?;
            for (provider, error) in skips {
                out.skipped.push(Skipped::ListFailed {
                    package: pkg.clone(),
                    provider,
                    error: Arc::new(error),
                });
            }
            entries.push(entry);
        }
        live(&rs)?;

        // 2. Candidates.
        let trusted = rs.listed_facts_trust().trusts();
        let rels: Vec<&str> = owners.iter().map(|p| rel_to(&file, p)).collect();
        let mut hints: FxHashMap<&str, Option<wax::Glob<'_>>> = FxHashMap::default();
        let mut cands: Vec<Cand<'_>> = Vec::new();
        let mut unknown = 0usize;
        for (owner, entry) in entries.iter().enumerate() {
            let rel = rels.get(owner).copied().unwrap_or_default();
            for listed in entry.listed.iter() {
                let hint = if trusted {
                    listed.facts.attach_hint()
                } else {
                    None
                };
                match hint {
                    Some([]) => {}
                    Some(hint) => {
                        out.with_entries += 1;
                        if hint_matches(hint, rel, &mut hints) {
                            cands.push(Cand {
                                owner,
                                listed,
                                hint_known: true,
                            });
                        } else {
                            out.explain(&listed.addr, ExplainReason::GlobNoMatch);
                        }
                    }
                    None if unknown < MAX_UNKNOWN_GETS => {
                        unknown += 1;
                        cands.push(Cand {
                            owner,
                            listed,
                            hint_known: false,
                        });
                    }
                    None => {
                        out.skipped.push(Skipped::FactsUnknownCap {
                            addr: listed.addr.clone(),
                            cap: MAX_UNKNOWN_GETS,
                        });
                        out.explain(&listed.addr, ExplainReason::FactsUnknownCap);
                    }
                }
            }
        }

        // 3. Metas.
        // Collected first. A stream over a borrowing closure, held across the
        // await, would make this future not `Send` for every lifetime, and a
        // command's future must be.
        let metas: Vec<_> = cands
            .iter()
            .map(|c| {
                let entry = entries.get(c.owner).cloned();
                let addr = c.listed.addr.clone();
                Arc::clone(&self).resolve_meta(Arc::clone(&rs), entry, addr)
            })
            .collect();
        let resolved: Vec<anyhow::Result<Option<Arc<Resolved>>>> = futures::stream::iter(metas)
            .buffered(self.fan_out.max(1))
            .collect()
            .await;
        let mut targets: Vec<Target<'_>> = Vec::new();
        for (cand, res) in cands.iter().zip(resolved) {
            let resolved = match res {
                Ok(Some(r)) => r,
                // Listed, but it does not exist: a listing is a set of
                // candidates. It is not a skip, and it has no entries.
                Ok(None) => {
                    if cand.hint_known {
                        out.with_entries = out.with_entries.saturating_sub(1);
                    }
                    out.explain(&cand.listed.addr, ExplainReason::NotFound);
                    continue;
                }
                Err(e) if is_cancellation(&rs, &e) => return Err(e),
                Err(e) => {
                    out.skipped.push(Skipped::GetFailed {
                        addr: cand.listed.addr.clone(),
                        error: Arc::new(e),
                    });
                    out.explain(&cand.listed.addr, ExplainReason::GetFailed);
                    continue;
                }
            };
            let has_entries = resolved.meta.as_ref().is_some_and(|m| !m.attach.is_empty());
            if !has_entries {
                out.explain(&cand.listed.addr, ExplainReason::NoAttachEntries);
                continue;
            }
            if !cand.hint_known {
                out.with_entries += 1;
            }
            targets.push(Target {
                cand,
                resolved,
                applied: 0,
            });
        }

        // 4. Scan.
        let mut applied: Vec<Applied<'_>> = Vec::new();
        let mut owner_of: Vec<usize> = Vec::new();
        for (t, target) in targets.iter_mut().enumerate() {
            let Some(meta) = target.resolved.meta.as_deref() else {
                continue;
            };
            let rel = rels.get(target.cand.owner).copied().unwrap_or_default();
            for (entry, globs) in meta.attach.iter().zip(target.resolved.globs.iter()) {
                if globs.as_ref().is_some_and(|g| g.matches(Path::new(rel))) {
                    applied.push(Applied { entry, file: rel });
                    owner_of.push(t);
                    target.applied += 1;
                }
            }
        }
        let scan = if hattach::patterns(&applied).next().is_some() {
            let bytes = match text {
                Some(text) => Ok(text),
                None => {
                    let path = self.cfg.root.join(&file);
                    hcore::blocking::run(move || read_capped(&path)).await?
                }
            };
            Some(match bytes {
                Ok(bytes) => self.scanner.scan(bytes, hattach::patterns(&applied)).await,
                Err(size) => Arc::new(hattach::Scan::too_large(size)),
            })
        } else {
            None
        };
        live(&rs)?;

        // 5. Rows.
        let expanded = hattach::expand(&applied, scan.as_deref());
        let addr_of_entry = |i: usize| {
            owner_of
                .get(i)
                .and_then(|&t| targets.get(t))
                .map(|t| t.cand.listed.addr.clone())
        };
        for skip in expanded.skipped {
            out.skipped.push(Skipped::Scan {
                addr: skip_entry(&skip).and_then(addr_of_entry),
                skip,
            });
        }
        // The scan caps each target's rows, not their sum. Past MAX_ROWS in
        // all, a row is counted for `explain` but not built.
        let mut placed: Vec<Vec<(At, Addr)>> = vec![Vec::new(); targets.len()];
        let mut counted: Vec<usize> = vec![0; targets.len()];
        let mut kept = 0usize;
        for row in expanded.rows {
            let Some((&t, target)) = owner_of
                .get(row.entry)
                .and_then(|t| Some((t, targets.get(*t)?)))
            else {
                continue;
            };
            if let Some(n) = counted.get_mut(t) {
                *n += 1;
            }
            if kept == MAX_ROWS {
                continue;
            }
            let addr = bind_addr(&target.cand.listed.addr, &row.bind);
            if let Some(slot) = placed.get_mut(t) {
                slot.push((row.at, addr));
                kept += 1;
            }
        }
        if counted.iter().sum::<usize>() > kept {
            out.skipped.push(Skipped::RowsTruncated { kept });
        }

        // The entrypoint flag: of the target, or of a family's first row.
        let probe_futs: Vec<_> = targets
            .iter()
            .zip(&placed)
            .map(|(target, rows)| {
                let probe = rows.first().map(|(_, first)| {
                    probe_addr(
                        target.resolved.meta.as_deref(),
                        &target.cand.listed.addr,
                        first,
                    )
                });
                let entry = entries.get(target.cand.owner).cloned();
                let listed = target.cand.listed.addr.clone();
                let engine = Arc::clone(&self);
                let rs = Arc::clone(&rs);
                async move {
                    let probe = probe?;
                    Some(engine.entrypoint(rs, entry, listed, probe).await)
                }
            })
            .collect();
        let probes: Vec<Option<anyhow::Result<Option<RunFlags>>>> =
            futures::stream::iter(probe_futs)
                .buffered(self.fan_out.max(1))
                .collect()
                .await;

        for (((target, rows), probe), count) in targets.iter().zip(placed).zip(probes).zip(counted)
        {
            let addr = &target.cand.listed.addr;
            let flags = match probe {
                // Matched, and every row past the cap: attached, none shown.
                None if count > 0 => {
                    out.explain(addr, ExplainReason::Attached { rows: count });
                    continue;
                }
                None => {
                    let reason = if target.applied == 0 {
                        ExplainReason::GlobNoMatch
                    } else {
                        ExplainReason::PatternZeroMatches
                    };
                    out.explain(addr, reason);
                    continue;
                }
                Some(Ok(Some(e))) => e,
                // The probed address (a family's first row) did not resolve.
                Some(Ok(None)) => {
                    out.explain(addr, ExplainReason::NotFound);
                    continue;
                }
                Some(Err(e)) if is_cancellation(&rs, &e) => return Err(e),
                Some(Err(e)) => {
                    out.skipped.push(Skipped::GetFailed {
                        addr: addr.clone(),
                        error: Arc::new(e),
                    });
                    out.explain(addr, ExplainReason::GetFailed);
                    continue;
                }
            };
            let Some(meta) = target.resolved.meta.as_deref() else {
                continue;
            };
            out.explain(addr, ExplainReason::Attached { rows: count });
            let title: Arc<str> = match &meta.doc {
                Some(d) if !d.title().is_empty() => Arc::clone(d.title()),
                _ => Arc::from(addr.name.as_str()),
            };
            let doc: Arc<str> = meta
                .doc
                .as_ref()
                .map_or_else(|| Arc::from(""), |d| Arc::clone(d.body()));
            for (at, row_addr) in rows {
                out.rows.push(Row {
                    argv: self.argv(flags.cached, &row_addr),
                    addr: row_addr,
                    title: Arc::clone(&title),
                    doc: Arc::clone(&doc),
                    at,
                    cwd: self.cfg.root.clone(),
                    entrypoint: flags.entrypoint,
                    cached: flags.cached,
                    endpoints: meta.endpoints.clone(),
                });
            }
        }

        hattach::sort_dedup(&mut out.rows);
        if let Some(line) = line {
            out.rows.retain(|r| r.at.holds(line));
        }
        let explain = explain.then(|| {
            let mut targets = std::mem::take(&mut out.explained);
            targets.sort_by(|a, b| addr_order(&a.addr, &b.addr));
            Explain {
                owners: owners.clone(),
                targets,
                patterns: scan.as_deref().map(pattern_counts).unwrap_or_default(),
                non_utf8_names,
            }
        });
        Ok(FileTargets {
            file,
            line,
            rows: out.rows,
            skipped: out.skipped,
            with_entries: out.with_entries,
            explain,
        })
    }

    /// A row's command: `heph run <addr>`, with `--force` for a cacheable
    /// target so a click re-runs instead of replaying a hit.
    fn argv(&self, cached: bool, addr: &Addr) -> Vec<String> {
        let mut argv = Vec::with_capacity(4);
        argv.push(self.heph_exe.to_string_lossy().into_owned());
        argv.push("run".to_owned());
        if cached {
            argv.push("--force".to_owned());
        }
        argv.push(addr.format());
        argv
    }

    /// `pkg`'s listing, from the cache or every provider's `list`, with the
    /// failed listings as `(provider, error)`. A listing with a failure is
    /// never cached.
    async fn owner_entry(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        pkg: &PkgBuf,
    ) -> anyhow::Result<(Arc<PackageEntry>, Vec<(String, anyhow::Error)>)> {
        if let Some(entry) = self.file_targets_cache.get(pkg) {
            return Ok((entry, Vec::new()));
        }
        let ticket = self.file_targets_cache.ticket(pkg);
        let executor: Arc<dyn hplugin::provider::ProviderExecutor> =
            Arc::new(crate::engine::result::EngineProviderExecutor::for_list(
                Arc::downgrade(&self),
                Arc::clone(rs),
            ));
        let mut scan = match Arc::clone(&self)
            .scan_package(rs, &executor, pkg.clone(), true)
            .await
        {
            Ok(scan) => scan,
            Err(e) if is_cancellation(rs, &e) => return Err(e),
            Err(e) => {
                let provider = provider_of(&e).to_owned();
                return Ok((Arc::new(PackageEntry::new(Vec::new())), vec![(provider, e)]));
            }
        };
        let skips = scan.take_skips();
        let listed = merge_listings(std::mem::take(&mut scan.candidates))
            .into_iter()
            .map(|c| Listed {
                addr: c.addr,
                facts: c.facts,
            })
            .collect();
        let entry = Arc::new(PackageEntry::new(listed));
        if skips.is_empty() {
            self.file_targets_cache
                .insert(pkg.clone(), ticket, Arc::clone(&entry));
        }
        Ok((entry, skips))
    }

    /// A candidate's meta and compiled entry globs: from its package entry,
    /// or its `get`. `None` when the listed candidate does not exist.
    async fn resolve_meta(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        entry: Option<Arc<PackageEntry>>,
        addr: Addr,
    ) -> anyhow::Result<Option<Arc<Resolved>>> {
        if let Some(hit) = entry
            .as_ref()
            .and_then(|e| e.resolved.lock().get(&addr).cloned())
        {
            return Ok(Some(hit));
        }
        let Some(spec) = skip_unresolvable(&addr, self.get_spec(rs, &addr).await)? else {
            return Ok(None);
        };
        let meta = spec.meta.clone();
        let globs = meta
            .as_deref()
            .map(|m| {
                m.attach
                    .iter()
                    .map(|e| EntryGlobs::new(e).ok())
                    .collect::<Box<[_]>>()
            })
            .unwrap_or_default();
        let resolved = Arc::new(Resolved { meta, globs });
        if let Some(entry) = entry {
            entry.resolved.lock().insert(addr, Arc::clone(&resolved));
        }
        Ok(Some(resolved))
    }

    /// The target listed as `listed`'s [`RunFlags`], from the def of `probe`
    /// (a parse, never a run). `None` when it does not resolve.
    async fn entrypoint(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        entry: Option<Arc<PackageEntry>>,
        listed: Addr,
        probe: Addr,
    ) -> anyhow::Result<Option<RunFlags>> {
        if let Some(hit) = entry
            .as_ref()
            .and_then(|e| e.entrypoints.lock().get(&listed).copied())
        {
            return Ok(Some(hit));
        }
        let Some(def) = skip_unresolvable(&probe, self.get_def(rs, &probe).await)? else {
            return Ok(None);
        };
        let flag = RunFlags::of(&def.target_def);
        if let Some(entry) = entry {
            entry.entrypoints.lock().insert(listed, flag);
        }
        Ok(Some(flag))
    }
}

/// A cancelled request ends the call.
fn live(rs: &RequestState) -> anyhow::Result<()> {
    if rs.ctoken().is_cancelled() {
        return Err(anyhow::Error::new(CancelledError));
    }
    Ok(())
}

/// The file's bytes for the scan, or (`Err`) its size when it is over
/// [`hattach::MAX_SCAN_BYTES`]. The size comes from its metadata, so an
/// oversized file is never opened. At most one byte past the limit is read,
/// so a file that grows after the stat costs no more.
fn read_capped(path: &Path) -> anyhow::Result<Result<Arc<[u8]>, u64>> {
    use std::io::Read as _;
    let limit = u64::try_from(hattach::MAX_SCAN_BYTES).unwrap_or(u64::MAX);
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading the metadata of {}", path.display()))?
        .len();
    if size > limit {
        return Ok(Err(size));
    }
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() > hattach::MAX_SCAN_BYTES {
        // Grew past the limit since the stat: at least this large.
        return Ok(Err(u64::try_from(bytes.len()).unwrap_or(u64::MAX)));
    }
    Ok(Ok(bytes.into()))
}

/// The address a target's entrypoint flag is read from. For a target that is
/// not a family, it is the listed one. For a family, it is its first row's,
/// with [`PROBE_PLACEHOLDER`] for every param still unbound.
fn probe_addr(meta: Option<&TargetMeta>, listed: &Addr, first: &Addr) -> Addr {
    let Some(meta) = meta.filter(|m| m.is_family()) else {
        return listed.clone();
    };
    let unbound = meta.unbound_params(first);
    if unbound.is_empty() {
        return first.clone();
    }
    let mut args = first.args.clone();
    for p in unbound {
        args.insert(p.as_str().to_owned(), PROBE_PLACEHOLDER.to_owned());
    }
    Addr::new(first.package.clone(), first.name.clone(), args)
}

/// `listed` with a row's bound values merged into its args.
fn bind_addr(listed: &Addr, bind: &[(Arc<str>, hmodel::htaddr::ParamValue)]) -> Addr {
    if bind.is_empty() {
        return listed.clone();
    }
    let mut args = listed.args.clone();
    for (k, v) in bind {
        args.insert(k.to_string(), v.as_str().to_owned());
    }
    Addr::new(listed.package.clone(), listed.name.clone(), args)
}

/// The entry a scan skip is about, if it is about one.
fn skip_entry(skip: &ScanSkip) -> Option<usize> {
    match skip {
        ScanSkip::PatternTooLarge { entry, .. }
        | ScanSkip::PatternInvalid { entry, .. }
        | ScanSkip::ValueUnaddressable { entry, .. } => Some(*entry),
        ScanSkip::FileTooLarge { .. }
        | ScanSkip::Binary
        | ScanSkip::LineTooLong { .. }
        | ScanSkip::MatchesTruncated { .. } => None,
    }
}

fn pattern_counts(scan: &hattach::Scan) -> Vec<PatternCount> {
    let mut counts = vec![0u32; scan.patterns.len()];
    for m in scan.matches.iter() {
        if let Some(c) = usize::try_from(m.pattern)
            .ok()
            .and_then(|i| counts.get_mut(i))
        {
            *c = c.saturating_add(1);
        }
    }
    scan.patterns
        .iter()
        .zip(counts)
        .map(|(p, matches)| PatternCount {
            pattern: Arc::clone(&p.source),
            matches,
        })
        .collect()
}

fn addr_order(a: &Addr, b: &Addr) -> std::cmp::Ordering {
    a.package
        .as_str()
        .cmp(b.package.as_str())
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.args.cmp(&b.args))
}

/// Whether a listed hint (globs relative to the package) matches `rel`. A
/// glob that does not compile decides nothing, so it reads as a match and the
/// candidate is resolved.
fn hint_matches<'h>(
    hint: &'h [String],
    rel: &str,
    compiled: &mut FxHashMap<&'h str, Option<wax::Glob<'h>>>,
) -> bool {
    hint.iter().any(|h| {
        compiled
            .entry(h.as_str())
            .or_insert_with(|| wax::Glob::new(h).ok())
            .as_ref()
            .is_none_or(|g| wax::Program::is_match(g, Path::new(rel)))
    })
}

/// `file` relative to `pkg`, one of its ancestors' packages.
fn rel_to<'f>(file: &'f str, pkg: &PkgBuf) -> &'f str {
    if pkg.is_empty() {
        return file;
    }
    file.strip_prefix(pkg.as_str())
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(file)
}

/// The client's root-relative path as components: `.` and empty segments
/// dropped, anything that could leave the root refused.
fn client_components(file: &str) -> Result<Vec<String>, FileTargetsRefused> {
    let outside = || FileTargetsRefused::OutsideRoot {
        path: file.to_owned(),
    };
    if file.starts_with('/') || file.contains('\0') || file.contains('\\') {
        return Err(outside());
    }
    let mut comps = Vec::new();
    for c in file.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(outside()),
            c => comps.push(c.to_owned()),
        }
    }
    if comps.is_empty() {
        return Err(FileTargetsRefused::Directory {
            path: file.to_owned(),
        });
    }
    Ok(comps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Missing,
}

#[derive(Debug)]
struct OnDisk {
    rel: String,
    kind: Kind,
    /// With `explain`: [`Explain::non_utf8_names`].
    non_utf8: Vec<String>,
}

/// Each component resolved to its directory entry: the exact name when there
/// is one, else the one entry equal to it ignoring case. The names come from
/// the directory listing on every OS, so a case-insensitive filesystem gives
/// the entry's own spelling too. From the first component that resolves to
/// nothing, the client's spelling is kept and the file is missing.
///
/// With `explain`, the directory the last component was looked up in is read
/// in full, and its entries that are not UTF-8 are kept, root-relative.
fn resolve_on_disk(root: &Path, comps: &[String], explain: bool) -> OnDisk {
    let mut dir = root.to_path_buf();
    let mut out: Vec<String> = Vec::with_capacity(comps.len());
    let mut found = true;
    let mut non_utf8 = Vec::new();
    for c in comps {
        if found {
            let mut names = Vec::new();
            let entry = entry_name(&dir, c, explain.then_some(&mut names));
            if explain {
                // Only the last directory read: the one the file's own name
                // was (or failed to be) found in.
                let prefix = out.join("/");
                non_utf8 = names
                    .iter()
                    .map(|n| {
                        if prefix.is_empty() {
                            n.clone()
                        } else {
                            format!("{prefix}/{n}")
                        }
                    })
                    .collect();
            }
            match entry {
                Some(name) => {
                    dir.push(&name);
                    out.push(name);
                    continue;
                }
                None => found = false,
            }
        }
        out.push(c.clone());
    }
    non_utf8.sort_unstable();
    let kind = if !found {
        Kind::Missing
    } else {
        match std::fs::metadata(&dir) {
            Ok(m) if m.is_dir() => Kind::Dir,
            Ok(_) => Kind::File,
            Err(_) => Kind::Missing,
        }
    };
    OnDisk {
        rel: out.join("/"),
        kind,
        non_utf8,
    }
}

/// `dir`'s entry for `name`: the exact one, else the one entry equal to it
/// ignoring case. `None` when none is equal, or when two or more are, which is
/// ambiguous. A name that is not UTF-8 is never chosen: no client can spell
/// it. With `non_utf8`, the whole directory is read and each such name is
/// pushed, escaped ([`escape_name`]).
fn entry_name(dir: &Path, name: &str, non_utf8: Option<&mut Vec<String>>) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    pick_entry(entries.flatten().map(|e| e.file_name()), name, non_utf8)
}

/// [`entry_name`] over a list of entry names, without the filesystem. Which
/// names can exist differs between filesystems (APFS refuses a non-UTF-8 name
/// and folds case by default), but the choice between them does not.
fn pick_entry(
    entries: impl Iterator<Item = std::ffi::OsString>,
    name: &str,
    mut non_utf8: Option<&mut Vec<String>>,
) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut lower: Option<String> = None;
    let mut exact: Option<String> = None;
    let mut folded: Option<String> = None;
    let mut ambiguous = false;
    for os in entries {
        let Some(n) = os.to_str() else {
            if let Some(names) = non_utf8.as_deref_mut() {
                names.push(escape_name(os.as_bytes()));
            }
            continue;
        };
        if n == name {
            if non_utf8.is_none() {
                return Some(n.to_owned());
            }
            exact = Some(n.to_owned());
        } else if fold_eq(n, name, &mut lower) {
            ambiguous |= folded.is_some();
            folded = Some(n.to_owned());
        }
    }
    if exact.is_some() {
        return exact;
    }
    if ambiguous { None } else { folded }
}

/// Whether `n` and `name` are equal ignoring case: `to_lowercase` of each,
/// equal. Two ASCII names compare in place and allocate nothing, because an
/// ASCII name's lowercase is its ASCII lowercase. Any other pair goes through
/// `to_lowercase`: a non-ASCII name can lowercase to ASCII (the Kelvin sign to
/// `k`) or by context (a final sigma). `lower` caches the lowercase of `name`.
fn fold_eq(n: &str, name: &str, lower: &mut Option<String>) -> bool {
    if n.is_ascii() && name.is_ascii() {
        return n.eq_ignore_ascii_case(name);
    }
    let lower = lower.get_or_insert_with(|| name.to_lowercase());
    n.to_lowercase() == *lower
}

/// A file name for display: its UTF-8 runs as they are, each other byte as
/// `\xNN`.
fn escape_name(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 8);
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        // An invalid byte is never ASCII, so this is always `\xNN`.
        out.extend(chunk.invalid().escape_ascii().map(char::from));
    }
    out
}

/// A candidate: a listed target the file's hint check let through.
struct Cand<'a> {
    owner: usize,
    listed: &'a Listed,
    /// Its hint was known (and matched): it was counted in `with_entries`.
    hint_known: bool,
}

/// A candidate with entries.
struct Target<'a> {
    cand: &'a Cand<'a>,
    resolved: Arc<Resolved>,
    /// How many of its entries' globs match the file.
    applied: usize,
}

struct Out {
    rows: Vec<Row>,
    skipped: Vec<Skipped>,
    with_entries: usize,
    /// Whether the call explains. Without it, [`Out::explain`] collects
    /// nothing, because the editor sends a codeLens request per keystroke.
    explaining: bool,
    explained: Vec<ExplainTarget>,
}

impl Out {
    fn new(explaining: bool) -> Self {
        Self {
            rows: Vec::new(),
            skipped: Vec::new(),
            with_entries: 0,
            explaining,
            explained: Vec::new(),
        }
    }

    fn explain(&mut self, addr: &Addr, reason: ExplainReason) {
        if !self.explaining {
            return;
        }
        self.explained.push(ExplainTarget {
            addr: addr.clone(),
            reason,
        });
    }
}

/// One listed target of an owner package.
#[derive(Debug)]
pub(crate) struct Listed {
    addr: Addr,
    facts: ListedFacts,
}

/// A resolved candidate: its meta, and each entry's globs compiled once
/// (`None` for one that does not compile, which matches nothing).
#[derive(Debug)]
pub(crate) struct Resolved {
    meta: Option<Arc<TargetMeta>>,
    globs: Box<[Option<EntryGlobs>]>,
}

/// One owner package in [`FileTargetsCache`]: its merged listing, and what
/// calls have resolved of it so far.
#[derive(Debug, Default)]
pub(crate) struct PackageEntry {
    listed: Box<[Listed]>,
    resolved: parking_lot::Mutex<FxHashMap<Addr, Arc<Resolved>>>,
    /// By listed address.
    entrypoints: parking_lot::Mutex<FxHashMap<Addr, RunFlags>>,
}

/// What a row's def says about how it runs: the `entrypoint` and `cached`
/// row fields, and so whether its `argv` carries `--force`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunFlags {
    entrypoint: bool,
    /// The target's result is cached: it is not an entrypoint (always
    /// uncached) and its def does not turn caching off (`cache = False`).
    cached: bool,
}

impl RunFlags {
    fn of(def: &TargetDef) -> Self {
        let entrypoint = def.entrypoint.is_some();
        Self {
            entrypoint,
            cached: !entrypoint && def.cache.enabled,
        }
    }
}

impl PackageEntry {
    fn new(listed: Vec<Listed>) -> Self {
        Self {
            listed: listed.into(),
            ..Self::default()
        }
    }
}

/// How many generation stripes packages hash into. Two packages sharing one
/// only cost a discarded fill.
const STRIPES: usize = 64;

/// Owner packages' listings, metas and entrypoint flags across calls, bounded
/// at [`CACHE_PACKAGES`]. Invalidating a package bumps its generation and
/// drops its entry. A fill records the generation it started at, and is not
/// inserted if the generation changed since. So a fill that races a save
/// cannot insert again what the save made stale.
pub(crate) struct FileTargetsCache {
    entries: quick_cache::sync::Cache<PkgBuf, Arc<PackageEntry>>,
    stripes: Box<[AtomicU64]>,
    /// Bumped by [`FileTargetsCache::invalidate_all`].
    epoch: AtomicU64,
    /// Held across a generation check and its insert, and across a bump and
    /// its removal, so neither interleaves with the other.
    lock: parking_lot::Mutex<()>,
}

/// The generation a fill started at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ticket {
    stripe: usize,
    generation: u64,
    epoch: u64,
}

impl Default for FileTargetsCache {
    fn default() -> Self {
        Self::with_capacity(CACHE_PACKAGES)
    }
}

impl std::fmt::Debug for FileTargetsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileTargetsCache")
            .field("packages", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl FileTargetsCache {
    pub(crate) fn with_capacity(packages: usize) -> Self {
        Self {
            entries: quick_cache::sync::Cache::new(packages),
            stripes: (0..STRIPES).map(|_| AtomicU64::new(0)).collect(),
            epoch: AtomicU64::new(0),
            lock: parking_lot::Mutex::new(()),
        }
    }

    fn stripe(pkg: &PkgBuf) -> usize {
        let mut h = rustc_hash::FxHasher::default();
        pkg.as_str().hash(&mut h);
        usize::try_from(h.finish() % STRIPES as u64).unwrap_or(0)
    }

    fn generation(&self, stripe: usize) -> u64 {
        self.stripes
            .get(stripe)
            .map_or(0, |g| g.load(Ordering::Acquire))
    }

    pub(crate) fn get(&self, pkg: &PkgBuf) -> Option<Arc<PackageEntry>> {
        self.entries.get(pkg)
    }

    /// Taken before a fill starts reading the package.
    pub(crate) fn ticket(&self, pkg: &PkgBuf) -> Ticket {
        let stripe = Self::stripe(pkg);
        Ticket {
            stripe,
            generation: self.generation(stripe),
            epoch: self.epoch.load(Ordering::Acquire),
        }
    }

    /// Insert a fill, unless the package was invalidated since `ticket`.
    /// True when inserted.
    pub(crate) fn insert(&self, pkg: PkgBuf, ticket: Ticket, entry: Arc<PackageEntry>) -> bool {
        let _held = self.lock.lock();
        if self.generation(ticket.stripe) != ticket.generation
            || self.epoch.load(Ordering::Acquire) != ticket.epoch
        {
            tracing::debug!(package = %pkg, "file targets fill discarded: invalidated meanwhile");
            return false;
        }
        self.entries.insert(pkg, entry);
        true
    }

    pub(crate) fn invalidate_package(&self, pkg: &PkgBuf) {
        let _held = self.lock.lock();
        if let Some(g) = self.stripes.get(Self::stripe(pkg)) {
            g.fetch_add(1, Ordering::AcqRel);
        }
        self.entries.remove(pkg);
    }

    pub(crate) fn invalidate_all(&self) {
        let _held = self.lock.lock();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.entries.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(s: &str) -> PkgBuf {
        PkgBuf::from(s)
    }

    fn entry() -> Arc<PackageEntry> {
        Arc::new(PackageEntry::default())
    }

    #[test]
    fn file_targets_cache_generation() {
        let cache = FileTargetsCache::default();

        // A fill that started before the invalidation is discarded.
        let ticket = cache.ticket(&pkg("a"));
        cache.invalidate_package(&pkg("a"));
        assert!(!cache.insert(pkg("a"), ticket, entry()));
        assert!(cache.get(&pkg("a")).is_none());

        // One that starts after it lands.
        let ticket = cache.ticket(&pkg("a"));
        assert!(cache.insert(pkg("a"), ticket, entry()));
        assert!(cache.get(&pkg("a")).is_some());

        // Another package's invalidation drops only that package: `b`'s
        // fill still lands unless `b` shares `a`'s stripe.
        let b_ticket = cache.ticket(&pkg("b"));
        cache.invalidate_package(&pkg("a"));
        assert!(cache.get(&pkg("a")).is_none());
        let shares = FileTargetsCache::stripe(&pkg("a")) == FileTargetsCache::stripe(&pkg("b"));
        assert_eq!(cache.insert(pkg("b"), b_ticket, entry()), !shares);

        // Invalidating everything (the config file, or a provider's module
        // such as a `.star` file) drops every package and every fill in
        // flight.
        let ticket = cache.ticket(&pkg("c"));
        let t2 = cache.ticket(&pkg("d"));
        assert!(cache.insert(pkg("d"), t2, entry()));
        cache.invalidate_all();
        assert_eq!(cache.len(), 0);
        assert!(!cache.insert(pkg("c"), ticket, entry()));
    }

    /// `Engine::invalidate_changed`: the config file drops every package. Any
    /// other file drops only its own directory's. That includes a `.star`
    /// file: the engine knows no plugin's files, and the buildfile LSP drops
    /// the other packages itself.
    #[test]
    fn invalidate_changed_scopes() {
        let (engine, _dir) = crate::engine::cache_test_support::test_engine();
        let cache = &engine.file_targets_cache;
        let fill = || {
            for p in ["", "a", "a/b", "c"] {
                let t = cache.ticket(&pkg(p));
                assert!(cache.insert(pkg(p), t, entry()));
            }
        };
        let present = || {
            ["", "a", "a/b", "c"]
                .into_iter()
                .filter(|p| cache.get(&pkg(p)).is_some())
                .collect::<Vec<_>>()
        };

        fill();
        engine.invalidate_changed("a/b/x_test.go");
        assert_eq!(present(), ["", "a", "c"]);
        engine.invalidate_changed("a/BUILD");
        assert_eq!(present(), ["", "c"]);
        engine.invalidate_changed("defs.star");
        assert_eq!(present(), ["c"]);

        for config in [hconfig::CONFIG_FILE_NAME, hconfig::CONFIG_FILE_NAME_LEGACY] {
            fill();
            engine.invalidate_changed(config);
            assert!(present().is_empty(), "{config}");
        }
    }

    #[test]
    fn file_targets_cache_bounded() {
        let cache = FileTargetsCache::default();
        for i in 0..CACHE_PACKAGES * 2 {
            let p = pkg(&format!("p{i}"));
            let t = cache.ticket(&p);
            assert!(cache.insert(p, t, entry()));
        }
        assert!(cache.len() <= CACHE_PACKAGES, "{}", cache.len());
        assert!(cache.len() > 0);

        let present = (0..CACHE_PACKAGES * 2)
            .map(|i| pkg(&format!("p{i}")))
            .find(|p| cache.get(p).is_some())
            .expect("something cached");
        let before = cache.len();
        cache.invalidate_package(&present);
        assert!(cache.get(&present).is_none());
        assert_eq!(cache.len(), before - 1);
    }

    /// The choice of a directory entry, on names that no default macOS
    /// filesystem can hold: a non-UTF-8 name, and two names that differ only in
    /// case. Without a filesystem, it is tested on every OS. In `crates/e2e`,
    /// `attach_non_utf8_names` and `attach_on_disk_names_case_fold_ambiguous`
    /// run it on disk where the filesystem allows it.
    #[test]
    fn pick_entry_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        let dir = |names: &[&[u8]]| -> Vec<OsString> {
            names
                .iter()
                .map(|n| OsString::from_vec(n.to_vec()))
                .collect()
        };
        let pick = |names: &[&[u8]], name: &str, explain: bool| {
            let mut non_utf8 = Vec::new();
            let got = pick_entry(
                dir(names).into_iter(),
                name,
                explain.then_some(&mut non_utf8),
            );
            (got, non_utf8)
        };
        let fold: &[&[u8]] = &[b"Foo_test.go", b"foo_test.go", b"caf\xe9_test.go"];

        // Exact wins over a case-folded twin, explained or not.
        for explain in [false, true] {
            assert_eq!(
                pick(fold, "foo_test.go", explain).0.as_deref(),
                Some("foo_test.go")
            );
            assert_eq!(
                pick(fold, "Foo_test.go", explain).0.as_deref(),
                Some("Foo_test.go")
            );
            // Two fold to it: ambiguous, so none.
            assert_eq!(pick(fold, "FOO_test.go", explain).0, None);
        }
        // One folds to it: that one.
        assert_eq!(
            pick(&[b"Foo_test.go"], "FOO_TEST.go", false).0.as_deref(),
            Some("Foo_test.go")
        );

        // A non-UTF-8 name is never chosen, not even for a lossy spelling;
        // explained, it is named escaped, whatever the exact match's position.
        assert_eq!(
            pick(fold, "caf\u{FFFD}_test.go", true),
            (None, vec![r"caf\xe9_test.go".to_owned()])
        );
        let (got, names) = pick(&[b"a_test.go", b"\xff\xfe", b"b\x80c"], "a_test.go", true);
        assert_eq!(got.as_deref(), Some("a_test.go"));
        assert_eq!(names, [r"\xff\xfe", r"b\x80c"]);
        // Not explained: nothing collected.
        assert_eq!(pick(fold, "caf\u{FFFD}_test.go", false), (None, Vec::new()));
    }

    /// The case fold agrees with comparing `to_lowercase()` on every pair. That
    /// includes the pairs where an ASCII-only shortcut would not: a non-ASCII
    /// name that lowercases to ASCII (the Kelvin sign), context-dependent
    /// lowercasing (a final sigma), and one that lengthens (`İ`).
    #[test]
    fn fold_eq_is_to_lowercase_equality() {
        let names = [
            "foo_test.go",
            "FOO_TEST.GO",
            "Foo_test.go",
            "foo_test.g",
            "",
            "k.go",
            "K.go",
            "\u{212A}.go",
            "ΟΔΟΣ.go",
            "οδος.go",
            "οδοσ.go",
            "ΟΔΟΣ.GO",
            "i\u{307}.go",
            "\u{130}.go",
            "I.go",
            "i.go",
            "ß.go",
            "SS.go",
            "café.go",
            "CAFÉ.go",
        ];
        for a in names {
            for b in names {
                let mut lower = None;
                assert_eq!(
                    fold_eq(a, b, &mut lower),
                    a.to_lowercase() == b.to_lowercase(),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    /// A call that does not explain collects no reasons, so it clones no
    /// address for a target that did not attach. codeLens calls on each edit.
    #[test]
    fn explain_collects_only_when_asked() -> anyhow::Result<()> {
        let addr = hmodel::htaddr::parse_addr("//p:t")?;
        let mut quiet = Out::new(false);
        quiet.explain(&addr, ExplainReason::GlobNoMatch);
        quiet.explain(&addr, ExplainReason::GetFailed);
        assert!(quiet.explained.is_empty());
        assert_eq!(quiet.explained.capacity(), 0, "nothing allocated");

        let mut asked = Out::new(true);
        asked.explain(&addr, ExplainReason::GlobNoMatch);
        assert_eq!(asked.explained.len(), 1);
        Ok(())
    }

    #[test]
    fn client_paths() {
        assert!(matches!(
            client_components("../x"),
            Err(FileTargetsRefused::OutsideRoot { .. })
        ));
        assert!(matches!(
            client_components("/abs"),
            Err(FileTargetsRefused::OutsideRoot { .. })
        ));
        assert!(matches!(
            client_components("a/../../x"),
            Err(FileTargetsRefused::OutsideRoot { .. })
        ));
        assert!(matches!(
            client_components("."),
            Err(FileTargetsRefused::Directory { .. })
        ));
        assert_eq!(
            client_components("./a//b/./c.go").ok(),
            Some(vec!["a".to_owned(), "b".to_owned(), "c.go".to_owned()])
        );
    }

    #[test]
    fn run_flags_follow_the_defs_cache() {
        use crate::engine::driver::targetdef::{CacheConfig, Entrypoint, Workdir};
        let cacheable = TargetDef {
            cache: CacheConfig::on(true),
            ..TargetDef::default()
        };
        assert_eq!(
            RunFlags::of(&cacheable),
            RunFlags {
                entrypoint: false,
                cached: true
            }
        );
        // `cache = False` on a target that is not an entrypoint: no
        // `cached`, so no `--force` either.
        let uncached = TargetDef {
            cache: CacheConfig::off(),
            ..TargetDef::default()
        };
        assert_eq!(
            RunFlags::of(&uncached),
            RunFlags {
                entrypoint: false,
                cached: false
            }
        );
        // An entrypoint is never cached, whatever its def's cache says.
        let entrypoint = TargetDef {
            cache: CacheConfig::on(true),
            entrypoint: Some(Entrypoint::new(false, Workdir::Caller)),
            ..TargetDef::default()
        };
        assert_eq!(
            RunFlags::of(&entrypoint),
            RunFlags {
                entrypoint: true,
                cached: false
            }
        );
    }

    #[test]
    fn probe_binds_a_familys_missing_params() -> anyhow::Result<()> {
        let meta = TargetMeta::check(&hattach::MetaDecl {
            params: vec![("test".to_owned(), None), ("port".to_owned(), None)],
            ..hattach::MetaDecl::default()
        })?
        .meta
        .expect("declares params");
        let listed = hmodel::htaddr::parse_addr("//p:dbg@v=host")?;
        let first = hmodel::htaddr::parse_addr("//p:dbg@test=TestA,v=host")?;
        assert_eq!(
            probe_addr(Some(&meta), &listed, &first).format(),
            "//p:dbg@port=0,test=TestA,v=host"
        );
        assert_eq!(probe_addr(None, &listed, &first), listed);
        Ok(())
    }
}
