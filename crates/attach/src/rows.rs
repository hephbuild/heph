//! From a file's applicable entries and its [`Scan`] to rows: where each
//! target sits in the file, and what each match binds.
//!
//! The resolver picks the entries (owners, candidates, globs) and builds the
//! final [`Row`]s (address, argv, title). This module is the pure step in
//! between.

use crate::entry::{AttachEntry, EntryKind};
use crate::scan::{FileSkip, PatternFailure, Scan};
use crate::template::BindInput;
use crate::{AttachPattern, EndpointSpec};
use hmodel::htaddr::{Addr, ParamValue, ParamValueRule};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a row sits in its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum At {
    /// The whole file.
    File,
    /// A fixed line.
    Line { line: u32 },
    /// A match, ranging to the line before the entry's next match, or to the
    /// end of the file.
    Symbol {
        line: u32,
        end_line: u32,
        symbol: Arc<str>,
    },
}

impl At {
    /// The row's line; `None` for a file row.
    pub fn line(&self) -> Option<u32> {
        match self {
            Self::File => None,
            Self::Line { line } | Self::Symbol { line, .. } => Some(*line),
        }
    }

    /// Whether `line` selects this row: every file row, a line row on that
    /// line, a symbol row whose range holds it. For display only.
    pub fn holds(&self, line: u32) -> bool {
        match self {
            Self::File => true,
            Self::Line { line: l } => *l == line,
            Self::Symbol {
                line: l, end_line, ..
            } => (*l..=*end_line).contains(&line),
        }
    }
}

/// One target attached to one file, as every client sees it.
#[derive(Debug, Clone)]
pub struct Row {
    pub addr: Addr,
    pub title: Arc<str>,
    pub doc: Arc<str>,
    pub at: At,
    /// `argv[0]` is the heph executable resolved once at startup.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub entrypoint: bool,
    pub cached: bool,
    /// What the target serves for a client to connect to, sorted by name.
    pub endpoints: Vec<EndpointSpec>,
}

/// Sorts rows by `(line, addr)`, file rows first, and drops later rows with
/// the same `(addr, line)`.
pub fn sort_dedup(rows: &mut Vec<Row>) {
    rows.sort_by(|a, b| {
        a.at.line()
            .cmp(&b.at.line())
            .then_with(|| addr_cmp(&a.addr, &b.addr))
    });
    rows.dedup_by(|b, a| a.addr == b.addr && a.at.line() == b.at.line());
}

fn addr_cmp(a: &Addr, b: &Addr) -> Ordering {
    a.package
        .as_str()
        .cmp(b.package.as_str())
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.args.cmp(&b.args))
}

/// An entry that applies to the file, with the file's on-disk path relative to
/// the entry's declaring package (what `{file}` binds).
#[derive(Debug, Clone, Copy)]
pub struct Applied<'a> {
    pub entry: &'a AttachEntry,
    pub file: &'a str,
}

/// A row before the resolver gives it an address: which entry, where, and the
/// values its binds rendered. The resolver merges those values into the args
/// of the entry's target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRow {
    /// Index into the `applied` slice given to [`expand`].
    pub entry: usize,
    pub at: At,
    /// Param name to value, sorted by name.
    pub bind: Vec<(Arc<str>, ParamValue)>,
}

/// Why the scan placed fewer rows than the entries asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanSkip {
    /// The file is over 8 MiB: file rows still appear, pattern rows do not.
    FileTooLarge { size: u64 },
    /// A NUL in the first 8 KiB.
    Binary,
    /// Lines over 4 KiB, not matched.
    LineTooLong { lines: u32, first_line: u32 },
    /// Over 10,000 matches; the first ones are kept.
    MatchesTruncated { kept: u32 },
    /// The entry's pattern compiles over its size limit.
    PatternTooLarge { entry: usize, pattern: Arc<str> },
    /// The entry's pattern passed validation and still failed to compile.
    PatternInvalid {
        entry: usize,
        pattern: Arc<str>,
        error: Arc<str>,
    },
    /// A bind rendered something that is not a param value (a capture with a
    /// `"`, a control character, `${`, a leading `-`, empty, too long). The
    /// row is dropped; the entry's other rows stay.
    ValueUnaddressable {
        entry: usize,
        line: Option<u32>,
        param: Arc<str>,
        rule: ParamValueRule,
    },
}

impl ScanSkip {
    /// The stable reason code clients and `--json` show.
    pub fn code(&self) -> &'static str {
        match self {
            Self::FileTooLarge { .. } => "file_too_large",
            Self::Binary => "binary",
            Self::LineTooLong { .. } => "line_too_long",
            Self::MatchesTruncated { .. } => "matches_truncated",
            Self::PatternTooLarge { .. } => "pattern_too_large",
            Self::PatternInvalid { .. } => "pattern_invalid",
            Self::ValueUnaddressable { .. } => "value_unaddressable",
        }
    }
}

/// What [`expand`] gives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expanded {
    /// In entry order, then file order.
    pub rows: Vec<EntryRow>,
    pub skipped: Vec<ScanSkip>,
}

/// The patterns `applied` needs scanned; none means no scan.
pub fn patterns<'a>(applied: &'a [Applied<'a>]) -> impl Iterator<Item = &'a AttachPattern> {
    applied.iter().filter_map(|a| a.entry.pattern())
}

/// Each applicable entry's rows for one file. `scan` is the file's scan with
/// at least every pattern of [`patterns`]; with `None`, pattern entries place
/// nothing.
pub fn expand(applied: &[Applied<'_>], scan: Option<&Scan>) -> Expanded {
    let mut out = Expanded::default();
    let scanned = scan.filter(|_| applied.iter().any(|a| a.entry.pattern().is_some()));
    if let Some(scan) = scanned {
        file_skips(scan, &mut out.skipped);
    }
    for (i, a) in applied.iter().enumerate() {
        match a.entry.kind() {
            EntryKind::File => {
                if let Some(bind) = render(i, a, None, &[], None, &mut out.skipped) {
                    out.rows.push(EntryRow {
                        entry: i,
                        at: At::File,
                        bind,
                    });
                }
            }
            EntryKind::Line(n) => out.rows.push(EntryRow {
                entry: i,
                at: At::Line { line: n.get() },
                bind: Vec::new(),
            }),
            EntryKind::Pattern(p) => {
                if let Some(scan) = scanned {
                    pattern_rows(i, a, p, scan, &mut out);
                }
            }
        }
    }
    out
}

fn file_skips(scan: &Scan, skipped: &mut Vec<ScanSkip>) {
    match scan.file {
        Some(FileSkip::TooLarge { size }) => skipped.push(ScanSkip::FileTooLarge { size }),
        Some(FileSkip::Binary) => skipped.push(ScanSkip::Binary),
        None => {}
    }
    if let Some(first_line) = scan.first_long_line {
        skipped.push(ScanSkip::LineTooLong {
            lines: scan.long_lines,
            first_line,
        });
    }
    if scan.truncated {
        skipped.push(ScanSkip::MatchesTruncated {
            kept: u32::try_from(scan.matches.len()).unwrap_or(u32::MAX),
        });
    }
}

fn pattern_rows(i: usize, a: &Applied<'_>, p: &AttachPattern, scan: &Scan, out: &mut Expanded) {
    if scan.file.is_some() {
        return;
    }
    let Some(index) = scan.pattern_index(p.source()) else {
        return;
    };
    match scan
        .patterns
        .get(index as usize)
        .and_then(|info| info.failure.as_ref())
    {
        Some(PatternFailure::TooLarge) => {
            out.skipped.push(ScanSkip::PatternTooLarge {
                entry: i,
                pattern: p.source().clone(),
            });
            return;
        }
        Some(PatternFailure::Invalid(error)) => {
            out.skipped.push(ScanSkip::PatternInvalid {
                entry: i,
                pattern: p.source().clone(),
                error: error.clone(),
            });
            return;
        }
        None => {}
    }
    let mut matches = scan
        .matches
        .iter()
        .filter(|m| m.pattern == index)
        .peekable();
    if a.entry.rows_per_file() {
        // `{symbols}`: one file row. An empty capture is left out: in an
        // alternation it would match everything.
        let mut seen = HashSet::new();
        let symbols: Vec<&str> = matches
            .map(|m| &*m.symbol)
            .filter(|s| !s.is_empty() && seen.insert(*s))
            .collect();
        if symbols.is_empty() {
            return;
        }
        if let Some(bind) = render(i, a, None, &symbols, None, &mut out.skipped) {
            out.rows.push(EntryRow {
                entry: i,
                at: At::File,
                bind,
            });
        }
        return;
    }
    while let Some(m) = matches.next() {
        let end_line = matches
            .peek()
            .map_or(scan.lines, |next| next.line.saturating_sub(1))
            .max(m.line);
        if let Some(bind) = render(i, a, Some(&m.symbol), &[], Some(m.line), &mut out.skipped) {
            out.rows.push(EntryRow {
                entry: i,
                at: At::Symbol {
                    line: m.line,
                    end_line,
                    symbol: m.symbol.clone(),
                },
                bind,
            });
        }
    }
}

/// Every bind of the entry rendered, or `None` (with the skip recorded) when
/// one of them is not a param value.
fn render(
    i: usize,
    a: &Applied<'_>,
    symbol: Option<&str>,
    symbols: &[&str],
    line: Option<u32>,
    skipped: &mut Vec<ScanSkip>,
) -> Option<Vec<(Arc<str>, ParamValue)>> {
    let input = BindInput {
        file: a.file,
        symbol,
        symbols,
    };
    let mut bind = Vec::with_capacity(a.entry.bind().len());
    for (param, template) in a.entry.bind() {
        match template.render(input) {
            Ok(value) => bind.push((param.clone(), value)),
            Err(e) => {
                skipped.push(ScanSkip::ValueUnaddressable {
                    entry: i,
                    line,
                    param: param.clone(),
                    rule: e.rule,
                });
                return None;
            }
        }
    }
    Some(bind)
}

/// An entry's globs, compiled once: [`AttachGlob::matches`] compiles per
/// call, and the resolver matches every candidate entry against every file.
///
/// [`AttachGlob::matches`]: crate::AttachGlob::matches
#[derive(Debug, Clone)]
pub struct EntryGlobs(Box<[wax::Glob<'static>]>);

impl EntryGlobs {
    pub fn new(entry: &AttachEntry) -> Result<Self, wax::BuildError> {
        entry
            .files()
            .iter()
            .map(|g| wax::Glob::new(g.as_str()).map(wax::Glob::into_owned))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Whether `rel`, relative to the declaring package, matches any of the
    /// entry's globs (wax semantics, case-sensitive).
    pub fn matches(&self, rel: &Path) -> bool {
        use wax::Program as _;
        self.0.iter().any(|g| g.is_match(rel))
    }
}
