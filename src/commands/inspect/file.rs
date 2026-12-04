//! `inspect file`: the targets attached to one file, and the command each
//! one runs, from [`Engine::file_targets`], the resolver the editor's lenses
//! use too (I8).

use crate::tui::session::SessionSlot;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use hattach::{At, Row, ScanSkip};
use serde::Serialize;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::meta_json::DebugView;
use crate::commands::progress_app::run_engine_command_out;
use crate::engine::request_state::RequestState;
use crate::engine::{
    Engine, Explain, ExplainReason, FileTargets, FileTargetsRefused, Skipped, get_cwp, get_root,
};
use crate::htaddr::Addr;
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The file, relative to the current directory or absolute, with an
    /// optional `:<line>` (1-based) to keep only the rows that line is in
    #[arg(value_name = "PATH[:LINE]", value_hint = clap::ValueHint::FilePath)]
    pub path: String,
    /// Also say why each target with attach entries in the owner packages
    /// did or did not attach, and each pattern's match count
    #[arg(long)]
    pub explain: bool,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<FileView>,
}

/// `inspect file --json`: the rows `heph/fileTargets` returns too (D9).
#[derive(Debug, Serialize, output::Record)]
pub struct FileView {
    /// The file, relative to the workspace root, spelled as on disk (D17).
    file: String,
    /// The line asked for, or null.
    line: Option<u32>,
    /// Sorted by line (file rows first), then address.
    rows: Vec<FileRow>,
    /// Why there are fewer rows than there could be.
    skipped: Vec<SkippedRow>,
    /// How many targets in the owner packages have attach entries, attached
    /// here or not: what an empty result's hint counts.
    with_entries: usize,
    /// With --explain: the owners consulted, why each target did or did not
    /// attach, and each pattern's match count; null otherwise.
    explain: Option<FileExplain>,
}

/// One target attached to the file, where, and the command that runs it.
#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct FileRow {
    /// The address the row runs: the listed one, with what the row binds.
    addr: Addr,
    /// The address split up.
    target: RowTarget,
    /// The doc's title, or the target's name when it has no doc.
    title: String,
    /// The doc's body; empty when there is none.
    doc: String,
    /// Where in the file the row sits. Display only: the address alone
    /// decides what runs (I9).
    at: RowAt,
    /// The command to run, ready to exec: `argv[0]` is the heph that answered.
    argv: Vec<String>,
    /// The directory to run it in: the workspace root.
    cwd: String,
    /// Whether the target is an entrypoint: it runs in the caller's
    /// environment, so its pass is not what CI runs (E3).
    entrypoint: bool,
    /// Whether a run can be a cache hit; `argv` carries `--force` when it can.
    cached: bool,
    /// What a debugger attaches with, or null.
    debug: Option<DebugView>,
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct RowTarget {
    package: String,
    name: String,
    args: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct RowAt {
    kind: AtKind,
    /// 1-based; null for a file row.
    line: Option<u32>,
    /// The last line of a symbol row's range (approximate: up to the line
    /// before the entry's next match); null otherwise.
    end_line: Option<u32>,
    /// What the pattern captured; null unless a symbol row.
    symbol: Option<String>,
}

/// Where a row sits: closed set, additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum AtKind {
    File,
    Line,
    Symbol,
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
}

#[derive(Debug, Clone, Serialize, output::Shape)]
pub struct PatternRow {
    pattern: String,
    matches: u32,
}

impl From<&Row> for FileRow {
    fn from(row: &Row) -> Self {
        let at = match &row.at {
            At::File => RowAt {
                kind: AtKind::File,
                line: None,
                end_line: None,
                symbol: None,
            },
            At::Line { line } => RowAt {
                kind: AtKind::Line,
                line: Some(*line),
                end_line: None,
                symbol: None,
            },
            At::Symbol {
                line,
                end_line,
                symbol,
            } => RowAt {
                kind: AtKind::Symbol,
                line: Some(*line),
                end_line: Some(*end_line),
                symbol: Some(symbol.to_string()),
            },
        };
        Self {
            target: RowTarget {
                package: row.addr.package.as_str().to_owned(),
                name: row.addr.name.clone(),
                args: row.addr.args.clone(),
            },
            addr: row.addr.clone(),
            title: row.title.to_string(),
            doc: row.doc.to_string(),
            at,
            argv: row.argv.clone(),
            cwd: row.cwd.to_string_lossy().into_owned(),
            entrypoint: row.entrypoint,
            cached: row.cached,
            debug: row.debug.as_ref().map(DebugView::from),
        }
    }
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
fn failure_text(error: &anyhow::Error) -> String {
    hplugin::diagnostic::cause_frames(error).join(": ")
}

/// A skip, said for a human (the text output's stderr line).
fn skip_message(s: &Skipped) -> String {
    match s {
        Skipped::ListFailed {
            package,
            provider,
            error,
        } => format!(
            "{}: provider {provider} could not list the package: {}",
            pkg_label(package.as_str()),
            failure_text(error)
        ),
        Skipped::GetFailed { addr, error } => {
            format!("{}: {}", addr.format(), failure_text(error))
        }
        Skipped::FactsUnknownCap { addr, cap } => format!(
            "{}: its attach hint is unknown, and the first {cap} such targets were resolved",
            addr.format()
        ),
        Skipped::Scan { addr, skip } => {
            let what = match skip {
                ScanSkip::FileTooLarge { size } => {
                    format!("{size} bytes: over the scan limit, so no pattern rows")
                }
                ScanSkip::Binary => "a NUL byte near the start: not scanned".to_owned(),
                ScanSkip::LineTooLong { lines, first_line } => format!(
                    "{lines} line(s) over the line limit, not matched (first: line {first_line})"
                ),
                ScanSkip::MatchesTruncated { kept } => {
                    format!("too many matches: the first {kept} are kept")
                }
                ScanSkip::PatternTooLarge { pattern, .. } => {
                    format!("pattern {pattern:?} compiles over its size limit")
                }
                ScanSkip::PatternInvalid { pattern, error, .. } => {
                    format!("pattern {pattern:?} does not compile: {error}")
                }
                ScanSkip::ValueUnaddressable {
                    line, param, rule, ..
                } => format!(
                    "{}the value bound to `{param}` is not a param value: it {}",
                    line.map(|l| format!("line {l}: ")).unwrap_or_default(),
                    rule.says()
                ),
            };
            match addr {
                Some(addr) => format!("{}: {what}", addr.format()),
                None => what,
            }
        }
    }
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
        }
    }
}

/// `path[:line]` split: a suffix of digits after the last `:` is the line.
fn split_line(arg: &str) -> anyhow::Result<(&str, Option<u32>)> {
    let Some((path, line)) = arg.rsplit_once(':') else {
        return Ok((arg, None));
    };
    if path.is_empty() || line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((arg, None));
    }
    let n: u32 = line
        .parse()
        .with_context(|| format!("{arg}: line `{line}` is not a line number"))?;
    if n == 0 {
        anyhow::bail!("{arg}: lines are 1-based");
    }
    Ok((path, Some(n)))
}

/// `path` relative to the workspace root: an absolute path under it, or a
/// relative one from the current package. Anything else is outside.
fn root_relative(path: &str, cwp: &str, root: &Path) -> Result<String, FileTargetsRefused> {
    let outside = || FileTargetsRefused::OutsideRoot {
        path: path.to_owned(),
    };
    let p = Path::new(path);
    if p.is_absolute() {
        let rel = p
            .strip_prefix(root)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| {
                // A root reached through a symlink (macOS's /tmp): compare the
                // resolved paths.
                let real = std::fs::canonicalize(p).ok()?;
                let root = std::fs::canonicalize(root).ok()?;
                real.strip_prefix(root).ok().map(Path::to_path_buf)
            });
        return rel
            .and_then(|r| r.to_str().map(str::to_owned))
            .ok_or_else(outside);
    }
    hmodel::htpkg::join_rel_checked(cwp, path).map_err(|_escapes| outside())
}

/// A row's command, pasteable into a shell: `heph`, then each argument
/// quoted only when it needs it.
fn shell_command(argv: &[String]) -> String {
    let mut out = String::from("heph");
    for arg in argv.iter().skip(1) {
        out.push(' ');
        shell_word(arg, &mut out);
    }
    out
}

/// `arg` as one POSIX shell word: bare when every byte is one no shell
/// treats specially (an address's `/ : @ = ,` included), else single-quoted
/// with each `'` written `'\''`.
fn shell_word(arg: &str, out: &mut String) {
    let bare = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'=' | b',' | b'+' | b'%'
                )
        });
    if bare {
        out.push_str(arg);
        return;
    }
    out.push('\'');
    out.push_str(&arg.replace('\'', r"'\''"));
    out.push('\'');
}

/// What a row's debug port is when the address does not bind it: the
/// param's default, read from the address's meta.
async fn debug_port(engine: &Arc<Engine>, rs: &Arc<RequestState>, row: &Row) -> Option<String> {
    let debug = row.debug.as_ref()?;
    if let Some(v) = row.addr.args.get(debug.port.as_str()) {
        return Some(v.clone());
    }
    let spec = Arc::clone(engine)
        .get_spec(rs.clone(), &row.addr)
        .await
        .ok()?;
    let meta = spec.meta.as_ref()?;
    let default = meta.params.get(debug.port.as_str())?.default.as_ref()?;
    Some(default.as_str().to_owned())
}

/// The package spelled as an address (`//a/b`; `//` at the root).
fn pkg_label(pkg: &str) -> String {
    format!("//{pkg}")
}

/// The text form: a header (without a line), one row per line, and a hint
/// when there is none.
fn render_text(ft: &FileTargets, ports: &[Option<String>]) -> Result<String, std::fmt::Error> {
    let mut out = String::new();
    let n = ft.rows.len();
    if ft.line.is_none() {
        writeln!(
            out,
            "{} — {n} target{}",
            ft.file,
            if n == 1 { "" } else { "s" }
        )?;
    }
    let at = |row: &Row| {
        row.at
            .line()
            .map_or_else(|| "file".to_owned(), |l| l.to_string())
    };
    let at_w = ft
        .rows
        .iter()
        .map(|r| at(r).len())
        .max()
        .unwrap_or(0)
        .max(4)
        + 2;
    let title_w = ft
        .rows
        .iter()
        .map(|r| r.title.chars().count() + 2)
        .max()
        .unwrap_or(0)
        .max(24);
    for (row, port) in ft.rows.iter().zip(ports) {
        write!(
            out,
            "  {:<at_w$}{:<title_w$}{}",
            at(row),
            row.title,
            shell_command(&row.argv)
        )?;
        if let Some(debug) = &row.debug {
            match port {
                Some(port) => write!(out, "    ({} on port {port})", debug.protocol)?,
                None => write!(out, "    ({})", debug.protocol)?,
            }
        }
        out.push('\n');
    }
    if ft.rows.is_empty() {
        out.push_str(&empty_hint(ft));
        out.push('\n');
    }
    Ok(out)
}

/// The one line an empty result ends with.
fn empty_hint(ft: &FileTargets) -> String {
    let dir = ft.file.rsplit_once('/').map_or("", |(d, _)| d);
    let pkg = pkg_label(dir);
    let n = ft.with_entries;
    let at = ft.line.map(|l| format!(" at line {l}")).unwrap_or_default();
    match n {
        0 => format!(
            "no targets attached{at}; no target in {pkg} or its parent packages has attach entries"
        ),
        _ if ft.line.is_some() => format!(
            "no targets attached{at}; {n} target{s} in {pkg} or its parent packages {have} attach entries (--explain)",
            s = if n == 1 { "" } else { "s" },
            have = if n == 1 { "has" } else { "have" },
        ),
        _ => format!(
            "no targets attached; {n} target{s} in {pkg} or its parent packages {have} attach entries, none match this file (--explain)",
            s = if n == 1 { "" } else { "s" },
            have = if n == 1 { "has" } else { "have" },
        ),
    }
}

/// `--explain`'s text: the owners, each target's reason, each pattern's
/// count, and, when rows are entrypoints, what CI runs instead (E3).
fn render_explain(ft: &FileTargets, explain: &Explain) -> Result<String, std::fmt::Error> {
    let mut out = String::from("explain:\n");
    let owners: Vec<String> = explain
        .owners
        .iter()
        .map(|p| pkg_label(p.as_str()))
        .collect();
    writeln!(out, "  owners: {}", owners.join(", "))?;
    if explain.targets.is_empty() {
        out.push_str("  no target in these packages has attach entries\n");
    }
    let addrs: Vec<String> = explain.targets.iter().map(|t| t.addr.format()).collect();
    let w = addrs.iter().map(String::len).max().unwrap_or(0) + 2;
    for (t, addr) in explain.targets.iter().zip(&addrs) {
        write!(out, "  {addr:<w$}{}", t.reason.code())?;
        if let ExplainReason::Attached { rows } = t.reason {
            write!(out, " ({rows} row{})", if rows == 1 { "" } else { "s" })?;
        }
        out.push('\n');
    }
    if !explain.patterns.is_empty() {
        out.push_str("  patterns:\n");
        for p in &explain.patterns {
            writeln!(
                out,
                "    {} match{}  {}",
                p.matches,
                if p.matches == 1 { "" } else { "es" },
                p.pattern
            )?;
        }
    }
    let entrypoints = ft.rows.iter().filter(|r| r.entrypoint && !r.cached).count();
    if entrypoints > 0 {
        writeln!(
            out,
            "  {entrypoints} row{} run an entrypoint: in your environment, uncached; a pass there is not a CI pass",
            if entrypoints == 1 { "" } else { "s" }
        )?;
        let mut reproducers: Vec<&Row> = ft.rows.iter().filter(|r| r.cached).collect();
        reproducers.dedup_by(|a, b| a.addr == b.addr);
        if reproducers.is_empty() {
            out.push_str("  no cached target is attached to this file to reproduce them\n");
        }
        for r in reproducers {
            writeln!(out, "  reproduce what CI runs:  {}", shell_command(&r.argv))?;
        }
    }
    Ok(out)
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let (path, line) = split_line(&args.path)?;
    let file = root_relative(path, get_cwp()?.as_str(), &get_root()?);
    let explain = args.explain;
    let json = args.out.clone();
    run_engine_command_out(
        format!("Attached to {path}"),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            let res = async {
                let file = file?;
                let ft = Arc::clone(&engine)
                    .file_targets(rs.clone(), &file, None, line, explain)
                    .await?;
                let ports = if json.enabled() {
                    Vec::new()
                } else {
                    let mut ports = Vec::with_capacity(ft.rows.len());
                    for row in &ft.rows {
                        ports.push(debug_port(&engine, &rs, row).await);
                    }
                    ports
                };
                anyhow::Ok((ft, ports))
            }
            .await;
            if json.enabled()
                && let Err(e) = &res
                && crate::engine::refusal::<FileTargetsRefused>(e).is_some()
            {
                crate::tui::paused!(ctx, { json.null(&cancelled) })?;
            }
            crate::commands::errors::finalize(&ctx, &rs, res, None, |(ft, ports)| {
                if json.enabled() {
                    let view = FileView {
                        file: ft.file.clone(),
                        line: ft.line,
                        rows: ft.rows.iter().map(FileRow::from).collect(),
                        skipped: ft.skipped.iter().map(SkippedRow::from).collect(),
                        with_entries: ft.with_entries,
                        explain: ft.explain.as_ref().map(FileExplain::from),
                    };
                    return json.record(&view, &cancelled);
                }
                let mut text = render_text(&ft, &ports).context("formatting the rows")?;
                if let Some(e) = &ft.explain {
                    text.push_str(&render_explain(&ft, e).context("formatting --explain")?);
                }
                std::io::stdout()
                    .lock()
                    .write_all(text.as_bytes())
                    .context("printing the attached targets")?;
                let mut stderr = std::io::stderr().lock();
                for s in &ft.skipped {
                    writeln!(stderr, "skipped ({}): {}", s.code(), skip_message(s))
                        .context("printing a skip")?;
                }
                Ok(())
            })
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn split_line_takes_a_trailing_number_only() {
        assert_eq!(split_line("a/b.go").unwrap(), ("a/b.go", None));
        assert_eq!(split_line("a/b.go:14").unwrap(), ("a/b.go", Some(14)));
        assert_eq!(split_line("a:b.go").unwrap(), ("a:b.go", None));
        assert_eq!(split_line("a/b.go:").unwrap(), ("a/b.go:", None));
        assert!(split_line("a/b.go:0").is_err());
        assert!(split_line("a/b.go:99999999999").is_err());
    }

    #[test]
    fn root_relative_stays_inside() {
        let root = Path::new("/ws");
        assert_eq!(root_relative("x.go", "p", root).unwrap(), "p/x.go");
        assert_eq!(root_relative("../x.go", "p", root).unwrap(), "x.go");
        assert_eq!(root_relative("/ws/p/x.go", "", root).unwrap(), "p/x.go");
        assert!(matches!(
            root_relative("../../x.go", "p", root),
            Err(FileTargetsRefused::OutsideRoot { .. })
        ));
        assert!(matches!(
            root_relative("/elsewhere/x.go", "", root),
            Err(FileTargetsRefused::OutsideRoot { .. })
        ));
    }

    /// Each skip's JSON reason is the engine's stable code, so the two lists
    /// cannot drift.
    #[test]
    fn skip_reason_is_the_engine_code() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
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
        ] {
            let e = Explain {
                owners: Vec::new(),
                targets: vec![crate::engine::ExplainTarget {
                    addr: crate::htaddr::parse_addr("//a:b").unwrap(),
                    reason,
                }],
                patterns: Vec::new(),
            };
            let json = serde_json::to_value(FileExplain::from(&e)).unwrap();
            assert_eq!(json["targets"][0]["reason"], reason.code());
        }
    }

    #[test]
    fn shell_command_quotes_only_what_needs_it() {
        let argv: Vec<String> = [
            "/bin/heph",
            "run",
            "//go/p:test_file@test=\"TestA|TestB\",v=host",
        ]
        .map(String::from)
        .to_vec();
        let cmd = shell_command(&argv);
        assert!(cmd.starts_with("heph run '//go/p:test_file@"), "{cmd}");
        assert_eq!(
            shlex::split(&cmd).unwrap(),
            [
                "heph",
                "run",
                "//go/p:test_file@test=\"TestA|TestB\",v=host"
            ]
        );
        let plain = shell_command(&["/bin/heph".into(), "run".into(), "//p:t@v=host".into()]);
        assert_eq!(plain, "heph run //p:t@v=host");
    }
}
