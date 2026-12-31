//! The symbol scan: every pattern that applies to one file, over that file's
//! bytes, in one pass. The result depends only on the patterns and the bytes,
//! so each cache here is keyed by content and cannot go stale.
//!
//! The caches are owned by a [`Scanner`], which the engine owns: no statics.
//! A test can inject the counters, to check that only `file_targets` scans
//! files (`no_scan_outside_file_targets`).
//!
//! | Cache | Key | Bound |
//! | --- | --- | --- |
//! | compiled patterns | the pattern string | 64 entries |
//! | pattern sets | xxh3-128 of the sorted distinct patterns | 64 entries |
//! | scans | (xxh3-128 of the bytes, the pattern-set key) | 16 MiB by weight, 4,096 entries |
//!
//! A scan runs on [`hcore::blocking::run`] with owned bytes, never on a
//! reactor or LSP loop thread, and concurrent scans of one key run once.

use crate::pattern::AttachPattern;
use quick_cache::Weighter;
use quick_cache::sync::Cache;
use regex::bytes::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use xxhash_rust::xxh3::{Xxh3Default, xxh3_128};

/// A file over this many bytes is not scanned (`file_too_large`).
pub const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;
/// A NUL in this many leading bytes makes a file `binary`.
pub const BINARY_PROBE_BYTES: usize = 8 * 1024;
/// A line over this many bytes (its `\n` and a trailing `\r` aside) is not
/// matched (`line_too_long`).
pub const MAX_LINE_BYTES: usize = 4 * 1024;
/// The most matches one scan keeps (`matches_truncated`).
pub const MAX_MATCHES: usize = 10_000;
/// The compiled size one pattern may reach (`pattern_too_large`).
pub const PATTERN_SIZE_LIMIT: usize = 1024 * 1024;
/// The compiled size of the union of a file's patterns. Over it, the scan runs
/// pattern by pattern, with the same matches.
pub const SET_SIZE_LIMIT: usize = 4 * 1024 * 1024;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// One match: a line on which a pattern matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Index into [`Scan::patterns`].
    pub pattern: u32,
    /// 1-based.
    pub line: u32,
    /// The capture group's text (empty when the group did not take part), or
    /// the whole match for a pattern with no group.
    pub symbol: Arc<str>,
}

/// Why a pattern places no rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternFailure {
    /// Compiles to more than [`PATTERN_SIZE_LIMIT`].
    TooLarge,
    /// Passed validation but did not compile. The message is `regex`'s.
    Invalid(Arc<str>),
}

/// One distinct pattern of a scan, and whether it compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternInfo {
    pub source: Arc<str>,
    pub failure: Option<PatternFailure>,
}

/// Why a whole file was not scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSkip {
    /// Over [`MAX_SCAN_BYTES`].
    TooLarge { size: u64 },
    /// A NUL in the first [`BINARY_PROBE_BYTES`].
    Binary,
}

/// What one scan of one file found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    /// The distinct patterns, sorted; [`Match::pattern`] indexes them. Empty
    /// when [`Scan::file`] is set.
    pub patterns: Arc<[PatternInfo]>,
    /// Set when the file was not scanned at all.
    pub file: Option<FileSkip>,
    /// In line order, then pattern order within a line.
    pub matches: Box<[Match]>,
    /// How many lines the file has: the last range's end.
    pub lines: u32,
    /// Lines over [`MAX_LINE_BYTES`], not matched.
    pub long_lines: u32,
    pub first_long_line: Option<u32>,
    /// Lines that are not UTF-8, skipped.
    pub invalid_utf8_lines: u32,
    /// More than [`MAX_MATCHES`] matched; the first ones are kept.
    pub truncated: bool,
    /// The patterns' union was over [`SET_SIZE_LIMIT`], so each ran alone.
    pub pattern_by_pattern: bool,
}

impl Scan {
    /// The scan of a file over [`MAX_SCAN_BYTES`], from its size alone: a
    /// caller that knows the size from the file's metadata need not read it.
    pub fn too_large(size: u64) -> Self {
        Self::skipped(FileSkip::TooLarge { size })
    }

    fn skipped(file: FileSkip) -> Self {
        Self {
            patterns: Arc::from([]),
            file: Some(file),
            matches: Box::default(),
            lines: 0,
            long_lines: 0,
            first_long_line: None,
            invalid_utf8_lines: 0,
            truncated: false,
            pattern_by_pattern: false,
        }
    }

    /// The index of `source` in [`Scan::patterns`].
    pub fn pattern_index(&self, source: &str) -> Option<u32> {
        let i = self
            .patterns
            .binary_search_by(|p| (*p.source).cmp(source))
            .ok()?;
        u32::try_from(i).ok()
    }

    fn weight(&self) -> u64 {
        let symbols: usize = self.matches.iter().map(|m| m.symbol.len() + 16).sum();
        let bytes = size_of::<Self>() + self.matches.len() * size_of::<Match>() + symbols;
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }
}

/// How often the scanner did what. Shared with whoever injected it.
#[derive(Debug, Default)]
pub struct ScanCounters {
    requests: AtomicU64,
    runs: AtomicU64,
    runs_off_loop: AtomicU64,
    compiles: AtomicU64,
    set_compiles: AtomicU64,
}

impl ScanCounters {
    /// Calls to [`Scanner::scan`], cached or not. Only `file_targets` may scan
    /// files, so this stays zero for every other operation.
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Scans that read the bytes (cache misses).
    pub fn runs(&self) -> u64 {
        self.runs.load(Ordering::Relaxed)
    }

    /// Of [`Self::runs`], those that ran as a blocking-pool job.
    pub fn runs_off_loop(&self) -> u64 {
        self.runs_off_loop.load(Ordering::Relaxed)
    }

    /// Single patterns compiled.
    pub fn compiles(&self) -> u64 {
        self.compiles.load(Ordering::Relaxed)
    }

    /// Pattern sets built.
    pub fn set_compiles(&self) -> u64 {
        self.set_compiles.load(Ordering::Relaxed)
    }
}

/// The scanner's bounds. [`Default`] gives the ones in the module's table.
#[derive(Debug, Clone, Copy)]
pub struct ScannerConfig {
    pub pattern_entries: usize,
    pub set_entries: usize,
    /// The scan cache's weight bound, in bytes.
    pub scan_weight: u64,
    /// The scan cache's entry bound: every entry weighs at least
    /// `scan_weight / scan_entries`, so files with no match still evict.
    pub scan_entries: u64,
    pub pattern_size_limit: usize,
    pub set_size_limit: usize,
}

impl Default for ScannerConfig {
    fn default() -> Self {
        Self {
            pattern_entries: 64,
            set_entries: 64,
            scan_weight: 16 * 1024 * 1024,
            scan_entries: 4096,
            pattern_size_limit: PATTERN_SIZE_LIMIT,
            set_size_limit: SET_SIZE_LIMIT,
        }
    }
}

/// The scan engine and its caches. Cheap to clone; clones share the caches.
#[derive(Clone)]
pub struct Scanner {
    inner: Arc<Inner>,
}

struct Inner {
    config: ScannerConfig,
    counters: Arc<ScanCounters>,
    patterns: Cache<Arc<str>, Compiled>,
    sets: Cache<u128, Arc<CompiledSet>>,
    scans: Cache<ScanKey, Arc<Scan>, ScanWeighter>,
}

type Compiled = Result<Arc<Regex>, PatternFailure>;

struct CompiledSet {
    info: Arc<[PatternInfo]>,
    /// Aligned with `info`; `None` where the pattern failed.
    regexes: Box<[Option<Arc<Regex>>]>,
    /// The union of the compiled patterns, and each of its members' index in
    /// `info`. `None` when over the set limit.
    set: Option<(RegexSet, Box<[u32]>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScanKey {
    bytes: u128,
    set: u128,
}

#[derive(Clone)]
struct ScanWeighter {
    min: u64,
}

impl Weighter<ScanKey, Arc<Scan>> for ScanWeighter {
    fn weight(&self, _: &ScanKey, scan: &Arc<Scan>) -> u64 {
        scan.weight().max(self.min)
    }
}

impl fmt::Debug for Scanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scanner")
            .field("config", &self.inner.config)
            .field("counters", &self.inner.counters)
            .field("scans", &self.inner.scans.len())
            .finish_non_exhaustive()
    }
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new(ScannerConfig::default(), Arc::default())
    }
}

impl Scanner {
    pub fn new(config: ScannerConfig, counters: Arc<ScanCounters>) -> Self {
        let min = (config.scan_weight / config.scan_entries.max(1)).max(1);
        // Four shards: a shard's weight bound is a quarter of the whole, and
        // an entry heavier than its shard is never kept. More shards would
        // turn away a full 10,000-match scan.
        let scans = quick_cache::OptionsBuilder::new()
            .shards(4)
            .estimated_items_capacity(usize::try_from(config.scan_entries).unwrap_or(4096))
            .weight_capacity(config.scan_weight)
            .build()
            .map(|options| {
                Cache::with_options(
                    options,
                    ScanWeighter { min },
                    Default::default(),
                    Default::default(),
                )
            })
            .unwrap_or_else(|_| {
                Cache::with_weighter(4096, config.scan_weight, ScanWeighter { min })
            });
        Self {
            inner: Arc::new(Inner {
                config,
                counters,
                patterns: Cache::new(config.pattern_entries.max(1)),
                sets: Cache::new(config.set_entries.max(1)),
                scans,
            }),
        }
    }

    pub fn counters(&self) -> &Arc<ScanCounters> {
        &self.inner.counters
    }

    /// Scans kept in the cache.
    pub fn cached_scans(&self) -> usize {
        self.inner.scans.len()
    }

    /// The scan cache's total weight, in bytes.
    pub fn cached_weight(&self) -> u64 {
        self.inner.scans.weight()
    }

    /// Compiled patterns kept, and compiled sets kept.
    #[cfg(test)]
    pub(crate) fn cached_compiled(&self) -> (usize, usize) {
        (self.inner.patterns.len(), self.inner.sets.len())
    }

    /// A scan of raw sources, on the calling thread. It lets a test scan with
    /// a pattern that validation refuses.
    #[cfg(test)]
    pub(crate) fn scan_sources(&self, bytes: &[u8], sources: &[Arc<str>]) -> Arc<Scan> {
        self.inner.scan_blocking(bytes, sources)
    }

    /// Scans `bytes` with every pattern in `patterns` (duplicates are one
    /// pattern), on the blocking pool. Concurrent scans of one key run once.
    pub async fn scan<'a>(
        &self,
        bytes: Arc<[u8]>,
        patterns: impl IntoIterator<Item = &'a AttachPattern>,
    ) -> Arc<Scan> {
        self.inner.counters.requests.fetch_add(1, Ordering::Relaxed);
        let mut sources: Vec<Arc<str>> = patterns.into_iter().map(|p| p.source().clone()).collect();
        sources.sort_unstable();
        sources.dedup();
        let inner = self.inner.clone();
        hcore::blocking::run(move || inner.scan_blocking(&bytes, &sources)).await
    }
}

impl Inner {
    /// `sources` sorted and distinct.
    fn scan_blocking(&self, bytes: &[u8], sources: &[Arc<str>]) -> Arc<Scan> {
        if let Some(skip) = file_skip(bytes) {
            return Arc::new(Scan::skipped(skip));
        }
        let key = set_key(sources);
        let Ok(set) = self.sets.get_or_insert_with(&key, || {
            Ok::<_, std::convert::Infallible>(Arc::new(self.compile_set(sources)))
        });
        let key = ScanKey {
            bytes: xxh3_128(bytes),
            set: key,
        };
        let Ok(scan) = self.scans.get_or_insert_with(&key, || {
            self.counters.runs.fetch_add(1, Ordering::Relaxed);
            if hcore::blocking::in_blocking_job() {
                self.counters.runs_off_loop.fetch_add(1, Ordering::Relaxed);
            }
            Ok::<_, std::convert::Infallible>(Arc::new(run(bytes, &set)))
        });
        scan
    }

    fn compile(&self, source: &Arc<str>) -> Compiled {
        let Ok(compiled) = self.patterns.get_or_insert_with(source, || {
            self.counters.compiles.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::convert::Infallible>(
                match RegexBuilder::new(source)
                    .size_limit(self.config.pattern_size_limit)
                    .build()
                {
                    Ok(re) => Ok(Arc::new(re)),
                    Err(regex::Error::CompiledTooBig(_)) => Err(PatternFailure::TooLarge),
                    Err(e) => Err(PatternFailure::Invalid(e.to_string().into())),
                },
            )
        });
        compiled
    }

    fn compile_set(&self, sources: &[Arc<str>]) -> CompiledSet {
        self.counters.set_compiles.fetch_add(1, Ordering::Relaxed);
        let mut info = Vec::with_capacity(sources.len());
        let mut regexes = Vec::with_capacity(sources.len());
        for source in sources {
            let compiled = self.compile(source);
            info.push(PatternInfo {
                source: source.clone(),
                failure: compiled.as_ref().err().cloned(),
            });
            regexes.push(compiled.ok());
        }
        let members: Vec<u32> = regexes
            .iter()
            .zip(0u32..)
            .filter_map(|(re, i)| re.as_ref().map(|_| i))
            .collect();
        let set = match RegexSetBuilder::new(
            members
                .iter()
                .filter_map(|&i| info.get(i as usize).map(|p| &*p.source)),
        )
        .size_limit(self.config.set_size_limit)
        .build()
        {
            Ok(set) => Some((set, members.into_boxed_slice())),
            Err(e) => {
                // Every member compiled alone, so this is the union's size:
                // scan pattern by pattern instead.
                tracing::debug!(patterns = sources.len(), error = %e, "attach pattern set over its limit; scanning pattern by pattern");
                None
            }
        };
        CompiledSet {
            info: info.into(),
            regexes: regexes.into_boxed_slice(),
            set,
        }
    }
}

fn file_skip(bytes: &[u8]) -> Option<FileSkip> {
    if bytes.len() > MAX_SCAN_BYTES {
        return Some(FileSkip::TooLarge {
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        });
    }
    let probe = bytes.get(..BINARY_PROBE_BYTES).unwrap_or(bytes);
    probe.contains(&0).then_some(FileSkip::Binary)
}

/// The pattern set's key: content-derived, never a slot id. Each pattern is
/// length-prefixed, so `["ab"]` and `["a", "b"]` differ.
pub(crate) fn set_key(sources: &[Arc<str>]) -> u128 {
    let mut h = Xxh3Default::new();
    for s in sources {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    }
    h.digest128()
}

/// The lines of `bytes`, 1-based: split at `\n`, a trailing `\r` dropped, a
/// BOM on line 1 stripped. A final `\n` ends the last line rather than
/// starting an empty one.
fn lines(bytes: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let body = bytes.strip_prefix(BOM).unwrap_or(bytes);
    let body = body.strip_suffix(b"\n").unwrap_or(body);
    let empty = bytes.is_empty();
    body.split(|&b| b == b'\n')
        .filter(move |_| !empty)
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .zip(1u32..)
        .map(|(line, n)| (n, line))
}

fn run(bytes: &[u8], set: &CompiledSet) -> Scan {
    let mut scan = Scan {
        patterns: set.info.clone(),
        file: None,
        matches: Box::default(),
        lines: 0,
        long_lines: 0,
        first_long_line: None,
        invalid_utf8_lines: 0,
        truncated: false,
        pattern_by_pattern: set.set.is_none(),
    };
    let mut matches = Vec::new();
    let mut push = |pattern: u32, line: u32, re: &Regex, text: &[u8], truncated: &mut bool| {
        if *truncated {
            return;
        }
        let Some(caps) = re.captures(text) else {
            return;
        };
        if matches.len() == MAX_MATCHES {
            *truncated = true;
            return;
        }
        let symbol = if re.captures_len() > 1 {
            caps.get(1).map_or(&[][..], |m| m.as_bytes())
        } else {
            caps.get(0).map_or(&[][..], |m| m.as_bytes())
        };
        matches.push(Match {
            pattern,
            line,
            symbol: String::from_utf8_lossy(symbol).into(),
        });
    };
    for (n, line) in lines(bytes) {
        scan.lines = n;
        if scan.truncated {
            continue;
        }
        if line.len() > MAX_LINE_BYTES {
            scan.long_lines += 1;
            scan.first_long_line.get_or_insert(n);
            continue;
        }
        if std::str::from_utf8(line).is_err() {
            scan.invalid_utf8_lines += 1;
            continue;
        }
        match &set.set {
            Some((union, members)) => {
                for i in union.matches(line).iter() {
                    let Some(&p) = members.get(i) else { continue };
                    if let Some(Some(re)) = set.regexes.get(p as usize) {
                        push(p, n, re, line, &mut scan.truncated);
                    }
                }
            }
            None => {
                for (re, p) in set.regexes.iter().zip(0u32..) {
                    if let Some(re) = re {
                        push(p, n, re, line, &mut scan.truncated);
                    }
                }
            }
        }
    }
    scan.matches = matches.into_boxed_slice();
    scan
}
