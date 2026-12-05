//! [`FileTargets`] as JSON: the one document `heph inspect file --json` prints
//! and `heph/fileTargets` returns, so the CLI and the editor cannot differ on
//! the same bytes (I8). Each row goes through [`hplugin::lsp::RowView`], the
//! rendering a lens's `heph.run` argument uses too.
//!
//! Lines are 1-based; an optional field is always present, as `null` when
//! unset. Add fields; never change one (`inspect file`'s field snapshot pins
//! them).

use crate::engine::{Explain, ExplainReason, FileTargets, Skipped};
use hattach::ScanSkip;
use hmodel::htaddr::Addr;
use hplugin::lsp::RowView;
use serde::Serialize;

/// `inspect file --json`: the rows `heph/fileTargets` returns too (D9).
#[derive(Debug, Serialize, output::Record)]
pub struct FileView {
    /// The file, relative to the workspace root, spelled as on disk (D17).
    file: String,
    /// The line asked for, or null.
    line: Option<u32>,
    /// Sorted by line (file rows first), then address.
    rows: Vec<RowView>,
    /// Why there are fewer rows than there could be.
    skipped: Vec<SkippedRow>,
    /// How many targets in the owner packages have attach entries, attached
    /// here or not: what an empty result's hint counts.
    with_entries: usize,
    /// With --explain: the owners consulted, why each target did or did not
    /// attach, and each pattern's match count; null otherwise.
    explain: Option<FileExplain>,
}

impl From<&FileTargets> for FileView {
    fn from(ft: &FileTargets) -> Self {
        Self {
            file: ft.file.clone(),
            line: ft.line,
            rows: ft.rows.iter().map(RowView::from).collect(),
            skipped: ft.skipped.iter().map(SkippedRow::from).collect(),
            with_entries: ft.with_entries,
            explain: ft.explain.as_ref().map(FileExplain::from),
        }
    }
}

/// Why rows are missing.
#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct SkippedRow {
    reason: SkipReason,
    /// The target concerned, when one is.
    addr: Option<Addr>,
    /// The package whose listing failed (`list_failed`).
    package: Option<String>,
    /// The provider whose listing failed (`list_failed`).
    provider: Option<String>,
    /// The failure, for a human: a `list`/`get` error chain, a pattern's
    /// compile error, the rule a bound value broke.
    error: Option<String>,
    /// The line concerned, when one is.
    line: Option<u32>,
    /// The pattern concerned (`pattern_too_large`, `pattern_invalid`).
    pattern: Option<String>,
    /// The param whose bound value was refused (`value_unaddressable`).
    param: Option<String>,
}

/// A skip's reason: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    ValueUnaddressable,
    FileTooLarge,
    LineTooLong,
    Binary,
    MatchesTruncated,
    PatternTooLarge,
    PatternInvalid,
    ListFailed,
    GetFailed,
    FactsUnknownCap,
    RowsTruncated,
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct FileExplain {
    /// The packages consulted: the file's, then each ancestor to the root.
    owners: Vec<String>,
    /// Every target with attach entries there, and why it did or did not
    /// attach.
    targets: Vec<ExplainRow>,
    /// Every pattern scanned, with its matches in the file.
    patterns: Vec<PatternRow>,
    /// The entries of the file's directory whose names are not UTF-8
    /// (root-relative, each invalid byte as `\xNN`): nothing attaches to
    /// them.
    non_utf8_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct ExplainRow {
    /// The listed address.
    addr: Addr,
    reason: ExplainCode,
    /// How many rows it gave before the line filter; null unless attached.
    rows: Option<usize>,
}

/// Why a target did or did not attach: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum ExplainCode {
    Attached,
    GlobNoMatch,
    PatternZeroMatches,
    NoAttachEntries,
    FactsUnknownCap,
    GetFailed,
    NotFound,
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct PatternRow {
    pattern: String,
    matches: u32,
}

impl From<&Skipped> for SkippedRow {
    fn from(s: &Skipped) -> Self {
        let mut row = Self {
            reason: SkipReason::ListFailed,
            addr: None,
            package: None,
            provider: None,
            error: None,
            line: None,
            pattern: None,
            param: None,
        };
        match s {
            Skipped::ListFailed {
                package,
                provider,
                error,
            } => {
                row.package = Some(package.as_str().to_owned());
                row.provider = Some(provider.clone());
                row.error = Some(failure_text(error));
            }
            Skipped::GetFailed { addr, error } => {
                row.reason = SkipReason::GetFailed;
                row.addr = Some(addr.clone());
                row.error = Some(failure_text(error));
            }
            Skipped::FactsUnknownCap { addr, .. } => {
                row.reason = SkipReason::FactsUnknownCap;
                row.addr = Some(addr.clone());
            }
            Skipped::RowsTruncated { .. } => row.reason = SkipReason::RowsTruncated,
            Skipped::Scan { addr, skip } => {
                row.addr = addr.clone();
                row.reason = match skip {
                    ScanSkip::FileTooLarge { .. } => SkipReason::FileTooLarge,
                    ScanSkip::Binary => SkipReason::Binary,
                    ScanSkip::LineTooLong { first_line, .. } => {
                        row.line = Some(*first_line);
                        SkipReason::LineTooLong
                    }
                    ScanSkip::MatchesTruncated { .. } => SkipReason::MatchesTruncated,
                    ScanSkip::PatternTooLarge { pattern, .. } => {
                        row.pattern = Some(pattern.to_string());
                        SkipReason::PatternTooLarge
                    }
                    ScanSkip::PatternInvalid { pattern, error, .. } => {
                        row.pattern = Some(pattern.to_string());
                        row.error = Some(error.to_string());
                        SkipReason::PatternInvalid
                    }
                    ScanSkip::ValueUnaddressable {
                        line, param, rule, ..
                    } => {
                        row.line = *line;
                        row.param = Some(param.to_string());
                        row.error = Some(format!("it {}", rule.says()));
                        SkipReason::ValueUnaddressable
                    }
                };
            }
        }
        row
    }
}

/// A `list`/`get` failure as one text: its diagnostic alone when it has one
/// (a refusal it restates is not said twice), else its frames, joined.
pub fn failure_text(error: &anyhow::Error) -> String {
    hplugin::diagnostic::cause_frames(error).join(": ")
}

/// Whether [`failure_text`] of a `get` failure already starts with the
/// target's address, so a line about that target does not say it again:
/// the params refusals are diagnosed in their own words, which name the
/// address first. Read from the typed refusal, never from the text.
pub fn failure_names_target(error: &anyhow::Error) -> bool {
    crate::engine::refusal::<crate::engine::ParamError>(error).is_some()
        || crate::engine::refusal::<hplugin::error::FamilyUnbound>(error).is_some()
}

impl From<&Explain> for FileExplain {
    fn from(e: &Explain) -> Self {
        Self {
            owners: e.owners.iter().map(|p| p.as_str().to_owned()).collect(),
            targets: e
                .targets
                .iter()
                .map(|t| {
                    let (reason, rows) = match t.reason {
                        ExplainReason::Attached { rows } => (ExplainCode::Attached, Some(rows)),
                        ExplainReason::GlobNoMatch => (ExplainCode::GlobNoMatch, None),
                        ExplainReason::PatternZeroMatches => {
                            (ExplainCode::PatternZeroMatches, None)
                        }
                        ExplainReason::NoAttachEntries => (ExplainCode::NoAttachEntries, None),
                        ExplainReason::FactsUnknownCap => (ExplainCode::FactsUnknownCap, None),
                        ExplainReason::GetFailed => (ExplainCode::GetFailed, None),
                        ExplainReason::NotFound => (ExplainCode::NotFound, None),
                    };
                    ExplainRow {
                        addr: t.addr.clone(),
                        reason,
                        rows,
                    }
                })
                .collect(),
            patterns: e
                .patterns
                .iter()
                .map(|p| PatternRow {
                    pattern: p.pattern.to_string(),
                    matches: p.matches,
                })
                .collect(),
            non_utf8_names: e.non_utf8_names.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ExplainTarget;
    use hmodel::htaddr::parse_addr;
    use std::sync::Arc;

    #[test]
    fn record_keys_subset_of_fields() {
        output::check_keys(&FileView {
            file: "a/b.go".into(),
            line: None,
            rows: Vec::new(),
            skipped: Vec::new(),
            with_entries: 0,
            explain: None,
        })
        .unwrap();
    }

    /// Each skip's JSON reason is the engine's stable code, so the two lists
    /// cannot drift.
    #[test]
    fn skip_reason_is_the_engine_code() {
        let addr = parse_addr("//a:b").unwrap();
        let pattern: Arc<str> = Arc::from("x");
        let skips = [
            Skipped::ListFailed {
                package: "a".into(),
                provider: "p".into(),
                error: Arc::new(anyhow::anyhow!("e")),
            },
            Skipped::GetFailed {
                addr: addr.clone(),
                error: Arc::new(anyhow::anyhow!("e")),
            },
            Skipped::FactsUnknownCap {
                addr: addr.clone(),
                cap: 256,
            },
            Skipped::RowsTruncated { kept: 1 },
            Skipped::Scan {
                addr: None,
                skip: ScanSkip::FileTooLarge { size: 1 },
            },
            Skipped::Scan {
                addr: None,
                skip: ScanSkip::Binary,
            },
            Skipped::Scan {
                addr: None,
                skip: ScanSkip::LineTooLong {
                    lines: 1,
                    first_line: 2,
                },
            },
            Skipped::Scan {
                addr: None,
                skip: ScanSkip::MatchesTruncated { kept: 1 },
            },
            Skipped::Scan {
                addr: Some(addr.clone()),
                skip: ScanSkip::PatternTooLarge {
                    entry: 0,
                    pattern: Arc::clone(&pattern),
                },
            },
            Skipped::Scan {
                addr: Some(addr.clone()),
                skip: ScanSkip::PatternInvalid {
                    entry: 0,
                    pattern,
                    error: Arc::from("e"),
                },
            },
            Skipped::Scan {
                addr: Some(addr),
                skip: ScanSkip::ValueUnaddressable {
                    entry: 0,
                    line: Some(3),
                    param: Arc::from("test"),
                    rule: hmodel::htaddr::ParamValueRule::LeadingDash,
                },
            },
        ];
        for s in &skips {
            let json = serde_json::to_value(SkippedRow::from(s)).unwrap();
            assert_eq!(json["reason"], s.code(), "{s:?}");
        }
    }

    #[test]
    fn explain_code_is_the_engine_code() {
        for reason in [
            ExplainReason::Attached { rows: 1 },
            ExplainReason::GlobNoMatch,
            ExplainReason::PatternZeroMatches,
            ExplainReason::NoAttachEntries,
            ExplainReason::FactsUnknownCap,
            ExplainReason::GetFailed,
            ExplainReason::NotFound,
        ] {
            let e = Explain {
                owners: Vec::new(),
                targets: vec![ExplainTarget {
                    addr: parse_addr("//a:b").unwrap(),
                    reason,
                }],
                patterns: Vec::new(),
                non_utf8_names: Vec::new(),
            };
            let json = serde_json::to_value(FileExplain::from(&e)).unwrap();
            assert_eq!(json["targets"][0]["reason"], reason.code());
        }
    }
}
