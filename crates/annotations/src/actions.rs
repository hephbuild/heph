//! File → actions: the rows one file gets, and why every other candidate
//! entry was skipped (target annotations spec, "File → actions", steps 4–7).
//!
//! The engine finds the file's package and reads its annotated targets'
//! entries into a [`PackageEntries`], the per-package unit the LSP caches.
//! [`render`] is the pure rest: match each entry's `files` against the
//! package-relative path, scan the text when an entry has `symbols`, fill the
//! placeholders, build each row's argv, and sort.
//!
//! The text is read lazily, only when a matched entry has `symbols`, and each
//! distinct pattern scans it once. `{file}` is the path relative to the
//! target's package (the path `files` matched), `{package_dir}` the package,
//! workspace-relative (`.` for the root), `{workspace}` the absolute root.

use crate::command::Command;
use crate::scan::{FileText, MAX_SCAN_FILE_BYTES, Scan, read_file_capped, scan};
use crate::schema::{Action, Protocol, Scope, SourceEntry, Transport};
use crate::template::{FileSymbolsRe, Placeholder, Rendered, Template, Vars, file_symbols_re};
use anyhow::Context as _;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;

/// The text output prints at most this many `skipped` lines, then `N more`.
/// `--json` and `heph/fileActions` are never truncated (D25).
pub const MAX_TEXT_SKIPPED: usize = 20;

/// Every annotated target of one package, its `heph.source` entries each
/// checked on its own: what the engine resolves per package, and what the
/// LSP caches.
#[derive(Debug, Clone)]
pub struct PackageEntries {
    /// Workspace-relative, no leading `//`; `""` is the root package.
    pub package: String,
    /// Whether the package's listing carried annotation keys for every
    /// target. `false`: some were fetched with `get` to find out
    /// (`no_listed_facts`).
    pub listed_facts: bool,
    /// The targets carrying `heph.source`, sorted by address.
    pub targets: Vec<TargetEntries>,
}

/// One target's `heph.source` entries, in the order written.
#[derive(Debug, Clone)]
pub struct TargetEntries {
    /// `//pkg:name`.
    pub addr: String,
    /// An invalid entry is its error, rendered: skipped as `invalid_entry`,
    /// never a failed file.
    pub entries: Vec<Result<SourceEntry, String>>,
}

/// The file whose actions are asked for.
#[derive(Debug, Clone, Copy)]
pub struct FileRef<'a> {
    /// The workspace root, absolute: `{workspace}`.
    pub workspace: &'a str,
    /// The file, workspace-relative and `/`-separated.
    pub path: &'a str,
}

/// A file inside the workspace, located without listing anything: what the
/// engine resolves a path to before it looks for the file's package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedFile {
    /// Canonical: what is read for a symbol scan.
    pub path: std::path::PathBuf,
    /// Workspace-relative, `/`-separated, never empty.
    pub rel: String,
}

impl LocatedFile {
    /// The directory holding the file, workspace-relative (`""` at the
    /// root): every file in it has the same owning package.
    pub fn dir(&self) -> &str {
        self.rel.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
}

/// Where the text a symbol scan reads comes from.
#[derive(Debug, Clone, Copy)]
pub enum Text<'a> {
    /// The editor's open buffer.
    Buffer(&'a [u8]),
    /// The file on disk, read only if an entry needs it.
    Disk(&'a Path),
}

/// Where a row's symbols were scanned from: `"disk"` or `"buffer"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output_derive::Shape)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Disk,
    Buffer,
}

/// `heph inspect file --json` and `heph/fileActions` (D23).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct FileActions {
    pub rows: Vec<Row>,
    /// Every candidate entry that made no row, and why. Never truncated.
    pub skipped: Vec<Skipped>,
}

/// One (target, entry). Every field is always present (D26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct Row {
    pub addr: String,
    pub action: Action,
    /// The file button's text: the entry's `label`, else the action.
    pub label: String,
    pub scope: Scope,
    pub source: Source,
    /// The literal argv of the file-level click.
    pub command: Vec<String>,
    /// Indices of the `command` elements holding the editor's `{port}`.
    pub port_slots: Vec<usize>,
    /// `command` shell-quoted, for people.
    pub command_text: String,
    /// Rendered, sorted by key; `{}` when empty.
    pub env: BTreeMap<String, String>,
    /// `null` on a row without `debug`.
    pub debug: Option<RowDebug>,
    /// The scan stopped at its symbol cap.
    pub truncated: bool,
    /// One per symbol found, when `scope` makes symbol buttons.
    pub symbols: Vec<SymbolAction>,
}

/// One symbol button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct SymbolAction {
    pub name: String,
    /// 0-based, as the LSP counts lines.
    pub line: u32,
    /// `symbols.label`, else the action.
    pub label: String,
    pub command: Vec<String>,
    pub port_slots: Vec<usize>,
    pub command_text: String,
}

/// How the editor attaches its debugger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct RowDebug {
    pub protocol: Protocol,
    pub transport: Transport,
    pub path_map: Vec<PathMapRow>,
}

/// One rendered `debug.path_map` rewrite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct PathMapRow {
    pub from: String,
    pub to: String,
}

/// Why a candidate made no row. `reason` is additive-only: a reader treats an
/// unknown value as a skip with no detail (D25).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Skipped {
    /// No package that lists a target contains the file (packages that list
    /// none are walked past).
    NoPackage { path: String },
    /// The package's listing left annotation keys unknown, so its targets
    /// were fetched with `get`. Reported whether or not rows came of it.
    NoListedFacts { package: String },
    /// The package has no target with `heph.source`.
    NoAnnotatedTargets { package: String },
    /// The entry fails the schema, an entry written for a newer heph
    /// included.
    InvalidEntry { addr: String, error: String },
    /// No glob in `files` matches `path`, the package-relative path tested.
    GlobMiss {
        addr: String,
        path: String,
        files: Vec<String>,
    },
    /// `scope = "symbols"` and no symbol button came of it.
    ScopeFiltered { addr: String, scope: Scope },
    /// `{file_symbols_re}` found no symbol: the row is omitted.
    NoSymbols { addr: String },
    /// `{file_symbols_re}` is over `cap` bytes: the row is omitted rather
    /// than run with a partial regex.
    SymbolsReTooLong { addr: String, cap: usize },
    /// The file is over `cap` bytes: not scanned, no symbol button made.
    FileTooLarge { path: String, cap: u64 },
}

impl Skipped {
    /// The `reason` tag.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoPackage { .. } => "no_package",
            Self::NoListedFacts { .. } => "no_listed_facts",
            Self::NoAnnotatedTargets { .. } => "no_annotated_targets",
            Self::InvalidEntry { .. } => "invalid_entry",
            Self::GlobMiss { .. } => "glob_miss",
            Self::ScopeFiltered { .. } => "scope_filtered",
            Self::NoSymbols { .. } => "no_symbols",
            Self::SymbolsReTooLong { .. } => "symbols_re_too_long",
            Self::FileTooLarge { .. } => "file_too_large",
        }
    }

    /// One line for a person.
    pub fn describe(&self) -> String {
        match self {
            Self::NoPackage { path } => format!(
                "{path}: no package with targets contains it; add a BUILD file with a \
                 target whose `heph.source` covers it"
            ),
            Self::NoListedFacts { package } => format!(
                "{package}: its listing left annotation keys unknown, so every target was fetched"
            ),
            Self::NoAnnotatedTargets { package } => format!(
                "{package}: no target has `heph.source`; this package owns the file, and \
                 packages above it are not considered. A button comes from a `heph.source` \
                 annotation on a target here (e.g. plugin-go annotates `:test` in a package \
                 with `_test.go` files)"
            ),
            Self::InvalidEntry { addr, error } => format!("{addr}: {error}"),
            Self::GlobMiss { addr, path, files } => {
                format!("{addr}: {path} matches none of {}", files.join(", "))
            }
            Self::ScopeFiltered { addr, scope } => format!(
                "{addr}: scope = \"{}\" and no symbol button came of it",
                scope.as_str()
            ),
            Self::NoSymbols { addr } => {
                format!("{addr}: `{{file_symbols_re}}` found no symbol, so the row is omitted")
            }
            Self::SymbolsReTooLong { addr, cap } => {
                format!("{addr}: `{{file_symbols_re}}` is over {cap} bytes, so the row is omitted")
            }
            Self::FileTooLarge { path, cap } => {
                format!("{path}: over {cap} bytes, not scanned for symbols")
            }
        }
    }
}

impl FileActions {
    /// The text output for `path`: each row with its command, each symbol
    /// with its 1-based line. `explain` adds the skipped candidates, at most
    /// [`MAX_TEXT_SKIPPED`] lines then `N more`. With no rows and no
    /// `explain`, one line pointing at `--explain`.
    pub fn text<'a>(&'a self, path: &'a str, explain: bool) -> TextOutput<'a> {
        TextOutput {
            actions: self,
            path,
            explain,
        }
    }
}

/// [`FileActions::text`], printed with `Display`.
#[derive(Debug, Clone, Copy)]
pub struct TextOutput<'a> {
    actions: &'a FileActions,
    path: &'a str,
    explain: bool,
}

impl fmt::Display for TextOutput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            actions,
            path,
            explain,
        } = *self;
        if actions.rows.is_empty() {
            writeln!(f, "no actions for {path}")?;
            if !explain {
                return writeln!(f, "`heph inspect file --explain {path}` says why");
            }
        }
        for row in &actions.rows {
            write!(
                f,
                "{}  {} ({}, scope {}",
                row.addr,
                row.label,
                row.action.as_str(),
                row.scope.as_str()
            )?;
            if let Some(d) = &row.debug {
                write!(f, ", {} over {}", d.protocol.as_str(), d.transport.as_str())?;
            }
            writeln!(f, ")")?;
            if row.scope.file() {
                writeln!(f, "  {}", row.command_text)?;
            }
            for s in &row.symbols {
                writeln!(
                    f,
                    "  line {} {}  {}",
                    u64::from(s.line) + 1,
                    s.name,
                    s.label
                )?;
                writeln!(f, "    {}", s.command_text)?;
            }
            if row.truncated {
                writeln!(f, "  (symbols truncated)")?;
            }
        }
        if explain && !actions.skipped.is_empty() {
            writeln!(f, "skipped:")?;
            for s in actions.skipped.iter().take(MAX_TEXT_SKIPPED) {
                writeln!(f, "  {}  {}", s.reason(), s.describe())?;
            }
            let more = actions.skipped.len().saturating_sub(MAX_TEXT_SKIPPED);
            if more > 0 {
                writeln!(f, "  {more} more")?;
            }
        }
        Ok(())
    }
}

/// `//pkg`, as a person reads a package.
fn package_label(package: &str) -> String {
    format!("//{package}")
}

/// The file's actions, given its package's entries (`None`: no package
/// contains it). Fails only when the text cannot be read.
pub fn render(
    file: &FileRef<'_>,
    package: Option<&PackageEntries>,
    text: Text<'_>,
) -> anyhow::Result<FileActions> {
    let Some(pkg) = package else {
        return Ok(FileActions {
            rows: Vec::new(),
            skipped: vec![Skipped::NoPackage {
                path: file.path.to_string(),
            }],
        });
    };
    let mut skipped = Vec::new();
    if !pkg.listed_facts {
        skipped.push(Skipped::NoListedFacts {
            package: package_label(&pkg.package),
        });
    }
    if pkg.targets.is_empty() {
        skipped.push(Skipped::NoAnnotatedTargets {
            package: package_label(&pkg.package),
        });
    }
    let rel = package_relative(file.path, &pkg.package)?;
    let vars = Vars {
        file: rel,
        package_dir: if pkg.package.is_empty() {
            "."
        } else {
            &pkg.package
        },
        workspace: file.workspace,
        symbol: None,
        file_symbols_re: None,
    };
    let mut ctx = Ctx {
        vars,
        source: match text {
            Text::Buffer(_) => Source::Buffer,
            Text::Disk(_) => Source::Disk,
        },
        text: Lazy::new(text),
        scans: HashMap::new(),
    };

    let mut rows: Vec<(SortKey, Row)> = Vec::new();
    for target in &pkg.targets {
        for (index, entry) in target.entries.iter().enumerate() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    skipped.push(Skipped::InvalidEntry {
                        addr: target.addr.clone(),
                        error: error.clone(),
                    });
                    continue;
                }
            };
            if !entry.matches_file(rel) {
                skipped.push(Skipped::GlobMiss {
                    addr: target.addr.clone(),
                    path: rel.to_string(),
                    files: entry.files.clone(),
                });
                continue;
            }
            match ctx.row(&target.addr, entry)? {
                Outcome::Row(row) => {
                    let key = SortKey {
                        symbol_only: !row.scope.file(),
                        line: if row.scope.file() {
                            0
                        } else {
                            row.symbols.first().map_or(0, |s| s.line)
                        },
                        action: row.action,
                        index,
                    };
                    rows.push((key, row));
                }
                Outcome::Skipped(s) => skipped.push(s),
                Outcome::Dropped => {}
            }
        }
    }
    if let Some(cap) = ctx.text.too_large() {
        skipped.push(Skipped::FileTooLarge {
            path: file.path.to_string(),
            cap,
        });
    }
    rows.sort_by(|(ka, ra), (kb, rb)| {
        (ka.symbol_only, ka.line, ka.action, &ra.addr, ka.index).cmp(&(
            kb.symbol_only,
            kb.line,
            kb.action,
            &rb.addr,
            kb.index,
        ))
    });
    Ok(FileActions {
        rows: rows.into_iter().map(|(_, r)| r).collect(),
        skipped,
    })
}

/// `path` relative to `package`, which must contain it.
fn package_relative<'a>(path: &'a str, package: &str) -> anyhow::Result<&'a str> {
    if package.is_empty() {
        return Ok(path);
    }
    path.strip_prefix(package)
        .and_then(|r| r.strip_prefix('/'))
        .filter(|r| !r.is_empty())
        .with_context(|| format!("{path} is not under the package //{package}"))
}

/// Rows sort file-level before symbol-only, then by line, action, address
/// and entry index.
#[derive(Debug, Clone, Copy)]
struct SortKey {
    symbol_only: bool,
    line: u32,
    action: Action,
    index: usize,
}

enum Outcome {
    Row(Row),
    Skipped(Skipped),
    /// The scan the row needed was refused (`file_too_large`, recorded once).
    Dropped,
}

/// The text, read on first use.
struct Lazy<'a> {
    src: Text<'a>,
    /// `None` until read; then the text, or `Err(cap)` when over the cap.
    loaded: Option<Result<Cow<'a, [u8]>, u64>>,
}

impl<'a> Lazy<'a> {
    fn new(src: Text<'a>) -> Self {
        Self { src, loaded: None }
    }

    /// The text, or `None` when it is over [`MAX_SCAN_FILE_BYTES`].
    fn get(&mut self) -> anyhow::Result<Option<&[u8]>> {
        if self.loaded.is_none() {
            self.loaded = Some(match self.src {
                Text::Buffer(b) => {
                    if u64::try_from(b.len()).unwrap_or(u64::MAX) > MAX_SCAN_FILE_BYTES {
                        Err(MAX_SCAN_FILE_BYTES)
                    } else {
                        Ok(Cow::Borrowed(b))
                    }
                }
                Text::Disk(path) => match read_file_capped(path)? {
                    FileText::Text(t) => Ok(Cow::Owned(t)),
                    FileText::TooLarge { cap, .. } => Err(cap),
                },
            });
        }
        Ok(match &self.loaded {
            Some(Ok(t)) => Some(t),
            _ => None,
        })
    }

    /// The cap the text was over, if it was read and was.
    fn too_large(&self) -> Option<u64> {
        match self.loaded {
            Some(Err(cap)) => Some(cap),
            _ => None,
        }
    }
}

struct Ctx<'a, 'e> {
    vars: Vars<'a>,
    source: Source,
    text: Lazy<'a>,
    /// One scan per distinct pattern.
    scans: HashMap<&'e str, Scan>,
}

impl<'e> Ctx<'_, 'e> {
    /// Scan for `symbols.pattern` unless it was scanned already; `false` when
    /// the text is over the cap.
    fn ensure_scan(&mut self, symbols: &'e crate::schema::Symbols) -> anyhow::Result<bool> {
        let key = symbols.pattern_source.as_str();
        if !self.scans.contains_key(key) {
            let Some(text) = self.text.get()? else {
                return Ok(false);
            };
            let found = scan(text, &symbols.pattern);
            self.scans.insert(key, found);
        }
        Ok(true)
    }

    /// The row a matched entry makes, or why it makes none.
    fn row(&mut self, addr: &str, entry: &'e SourceEntry) -> anyhow::Result<Outcome> {
        let wants_re = entry
            .args
            .iter()
            .any(|t| t.placeholders().any(|p| p == Placeholder::FileSymbolsRe));
        let symbol_buttons = entry.scope.symbols();
        let pattern = match &entry.symbols {
            Some(symbols) if symbol_buttons || wants_re => {
                if !self.ensure_scan(symbols)? {
                    // Too large: drop the rows that cannot exist without the
                    // scan; a file button that does not need it stays.
                    if wants_re || !entry.scope.file() {
                        return Ok(Outcome::Dropped);
                    }
                    None
                } else {
                    Some(symbols.pattern_source.as_str())
                }
            }
            _ => None,
        };
        let scan = pattern.and_then(|p| self.scans.get(p));
        let found = scan.map_or(&[][..], |s| s.symbols.as_slice());
        if !entry.scope.file() && found.is_empty() {
            return Ok(Outcome::Skipped(Skipped::ScopeFiltered {
                addr: addr.to_string(),
                scope: entry.scope,
            }));
        }
        let file_re = if wants_re {
            match file_symbols_re(found.iter().map(|s| s.name.as_str())) {
                FileSymbolsRe::Value(v) => Some(v),
                FileSymbolsRe::NoSymbols => {
                    return Ok(Outcome::Skipped(Skipped::NoSymbols {
                        addr: addr.to_string(),
                    }));
                }
                FileSymbolsRe::TooLong { cap } => {
                    return Ok(Outcome::Skipped(Skipped::SymbolsReTooLong {
                        addr: addr.to_string(),
                        cap,
                    }));
                }
            }
        } else {
            None
        };
        let built = self.build(
            addr,
            entry,
            file_re.as_deref(),
            if symbol_buttons { found } else { &[] },
            scan.is_some_and(|s| s.truncated),
        );
        // The schema keeps every placeholder where its value exists, so a
        // render error is an entry this heph cannot fill: skipped, as any
        // invalid entry is.
        Ok(match built {
            Ok(row) => Outcome::Row(row),
            Err(e) => Outcome::Skipped(Skipped::InvalidEntry {
                addr: addr.to_string(),
                error: format!("{e:#}"),
            }),
        })
    }

    fn build(
        &self,
        addr: &str,
        entry: &SourceEntry,
        file_re: Option<&str>,
        symbols: &[crate::scan::Symbol],
        truncated: bool,
    ) -> anyhow::Result<Row> {
        let vars = &self.vars;
        let env: Vec<(&str, Rendered)> = entry
            .env
            .iter()
            .map(|(k, t)| {
                Ok((
                    k.as_str(),
                    t.render(vars).with_context(|| format!("env.{k}"))?,
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        let force = entry.action != Action::Debug;
        // A stdio debug session is a byte-exact pipe (I9): only `--raw` keeps
        // heph's own output off the stdout the editor speaks the protocol on.
        let raw = entry
            .debug
            .as_ref()
            .is_some_and(|d| d.transport == crate::schema::Transport::Stdio);
        let command = |args: &[Template], vars: &Vars<'_>| -> anyhow::Result<Command> {
            let args = args
                .iter()
                .map(|t| t.render(vars))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok(Command::heph_run(
                addr,
                force,
                raw,
                env.iter().map(|(k, v)| (*k, v)),
                &args,
            ))
        };
        let file_cmd = command(
            &entry.args,
            &Vars {
                file_symbols_re: file_re,
                ..*vars
            },
        )
        .context("args")?;
        let symbol_actions = match &entry.symbols {
            Some(sym) => symbols
                .iter()
                .map(|s| {
                    let cmd = command(
                        &sym.args,
                        &Vars {
                            symbol: Some(&s.name),
                            ..*vars
                        },
                    )
                    .context("symbols.args")?;
                    Ok(SymbolAction {
                        name: s.name.clone(),
                        line: s.line,
                        label: entry.symbol_label().to_string(),
                        command_text: cmd.text(),
                        command: cmd.argv,
                        port_slots: cmd.port_slots,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        let debug = entry
            .debug
            .as_ref()
            .map(|d| {
                let path_map = d
                    .path_map
                    .iter()
                    .map(|pm| {
                        Ok(PathMapRow {
                            from: pm.from.render(vars)?.text,
                            to: pm.to.render(vars)?.text,
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
                    .context("debug.path_map")?;
                anyhow::Ok(RowDebug {
                    protocol: d.protocol,
                    transport: d.transport,
                    path_map,
                })
            })
            .transpose()?;
        Ok(Row {
            addr: addr.to_string(),
            action: entry.action,
            label: entry.file_label().to_string(),
            scope: entry.scope,
            source: self.source,
            command_text: file_cmd.text(),
            command: file_cmd.argv,
            port_slots: file_cmd.port_slots,
            env: env
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.text))
                .collect(),
            debug,
            truncated,
            symbols: symbol_actions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::parse_source_entries;
    use hcore::htvalue::Value;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn list(vs: &[&str]) -> Value {
        Value::List(vs.iter().map(|v| s(v)).collect())
    }

    fn map(kv: Vec<(&str, Value)>) -> Value {
        Value::Map(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn pkg(package: &str, targets: Vec<(&str, Value)>) -> PackageEntries {
        PackageEntries {
            package: package.to_string(),
            listed_facts: true,
            targets: targets
                .into_iter()
                .map(|(addr, v)| TargetEntries {
                    addr: addr.to_string(),
                    entries: parse_source_entries(&v)
                        .into_iter()
                        .map(|r| r.map_err(|e| format!("{e:#}")))
                        .collect(),
                })
                .collect(),
        }
    }

    fn render_buf(path: &str, p: &PackageEntries, text: &str) -> FileActions {
        render(
            &FileRef {
                workspace: "/ws root",
                path,
            },
            Some(p),
            Text::Buffer(text.as_bytes()),
        )
        .unwrap()
    }

    const SYM: &str = r"^sym (\S+)$";

    /// `placeholder_substitution`, the resolver's half: values filled
    /// verbatim as one element, `{port}` slots in args and env, a symbol
    /// holding `{port}` never a slot, and `{file_symbols_re}`'s three ends.
    #[test]
    fn placeholder_substitution() {
        // Spaces and non-ASCII, filled verbatim; `{file}` is package-relative.
        let p = pkg(
            "my dir",
            vec![(
                "//my dir:t",
                map(vec![
                    ("action", s("run")),
                    ("files", list(&["**/*.go"])),
                    ("args", list(&["{file}", "{package_dir}", "{workspace}"])),
                ]),
            )],
        );
        let fa = render_buf("my dir/sub/été x.go", &p, "");
        let row = &fa.rows[0];
        assert_eq!(
            row.command,
            [
                "heph",
                "run",
                "--force",
                "//my dir:t",
                "--",
                "sub/été x.go",
                "my dir",
                "/ws root"
            ]
        );
        assert_eq!(
            shlex::split(&row.command_text).unwrap(),
            row.command,
            "{}",
            row.command_text
        );
        assert_eq!(row.source, Source::Buffer);

        // The root package's directory is `.`.
        let p = pkg(
            "",
            vec![(
                "//:t",
                map(vec![
                    ("action", s("run")),
                    ("files", list(&["*.go"])),
                    ("args", list(&["{package_dir}", "{file}"])),
                ]),
            )],
        );
        assert_eq!(
            render_buf("a.go", &p, "").rows[0].command[5..],
            [".".to_string(), "a.go".to_string()]
        );

        // `{port}` in args and in an env value: each element keeps it, and
        // the env's slot is its `K=V` element. No `--force` on debug.
        let p = pkg(
            "p",
            vec![(
                "//p:d",
                map(vec![
                    ("action", s("debug")),
                    ("files", list(&["*.txt"])),
                    ("args", list(&["--listen=127.0.0.1:{port}", "{{port}}"])),
                    (
                        "env",
                        map(vec![("P", s("--inspect={port}")), ("A", s("1"))]),
                    ),
                    (
                        "symbols",
                        map(vec![("pattern", s(SYM)), ("args", list(&["{symbol}"]))]),
                    ),
                    ("debug", map(vec![("protocol", s("v8-inspector"))])),
                ]),
            )],
        );
        let fa = render_buf("p/f.txt", &p, "sym x{port}\n");
        let row = &fa.rows[0];
        assert_eq!(
            row.command,
            [
                "heph",
                "run",
                "--env",
                "A=1",
                "--env",
                "P=--inspect={port}",
                "//p:d",
                "--",
                "--listen=127.0.0.1:{port}",
                "{port}"
            ]
        );
        assert_eq!(
            row.port_slots,
            [5, 8],
            "the `{{{{port}}}}` element is no slot"
        );
        assert!(row.command_text.contains("{port}"));
        assert_eq!(
            row.env,
            BTreeMap::from([
                ("A".to_string(), "1".to_string()),
                ("P".to_string(), "--inspect={port}".to_string())
            ])
        );
        let sym = &row.symbols[0];
        assert_eq!(sym.name, "x{port}");
        assert_eq!(sym.command.last().map(String::as_str), Some("x{port}"));
        assert_eq!(sym.port_slots, [5], "the symbol's `{{port}}` is no slot");

        // A stdio debug session's command carries `--raw`, file and symbol
        // buttons alike (I9); a tcp one does not (above).
        let p = pkg(
            "p",
            vec![(
                "//p:dap",
                map(vec![
                    ("action", s("debug")),
                    ("files", list(&["*.txt"])),
                    (
                        "symbols",
                        map(vec![("pattern", s(SYM)), ("args", list(&["{symbol}"]))]),
                    ),
                    (
                        "debug",
                        map(vec![("protocol", s("dap")), ("transport", s("stdio"))]),
                    ),
                ]),
            )],
        );
        let fa = render_buf("p/f.txt", &p, "sym a\n");
        let row = &fa.rows[0];
        assert_eq!(row.command, ["heph", "run", "--raw", "//p:dap"]);
        assert_eq!(
            row.symbols[0].command,
            ["heph", "run", "--raw", "//p:dap", "--", "a"]
        );

        // `{file_symbols_re}`: zero matches, a duplicate, over the cap.
        let fsre = || {
            pkg(
                "p",
                vec![(
                    "//p:t",
                    map(vec![
                        ("action", s("test")),
                        ("files", list(&["*.txt"])),
                        ("args", list(&["^(?:{file_symbols_re})$"])),
                        (
                            "symbols",
                            map(vec![("pattern", s(SYM)), ("args", list(&["{symbol}"]))]),
                        ),
                    ]),
                )],
            )
        };
        let fa = render_buf("p/f.txt", &fsre(), "nothing here\n");
        assert!(fa.rows.is_empty());
        assert_eq!(
            fa.skipped,
            [Skipped::NoSymbols {
                addr: "//p:t".to_string()
            }]
        );
        let fa = render_buf("p/f.txt", &fsre(), "sym A\nsym a.b\nsym A\n");
        assert_eq!(fa.rows[0].command.last().unwrap(), r"^(?:A|a\.b)$");
        assert_eq!(fa.rows[0].symbols.len(), 3, "every line's button stays");
        let long: String = (0..400)
            .map(|i| format!("sym {i:0>100}\n"))
            .collect::<String>();
        let fa = render_buf("p/f.txt", &fsre(), &long);
        assert!(fa.rows.is_empty());
        assert_eq!(
            fa.skipped,
            [Skipped::SymbolsReTooLong {
                addr: "//p:t".to_string(),
                cap: crate::FILE_SYMBOLS_RE_CAP
            }]
        );
    }

    /// Rows sort file-level before symbol-only, then by line, action
    /// (`test`, `run`, `debug`) and address.
    #[test]
    fn rows_sort_in_the_documented_order() {
        let file = |action: &str| {
            let mut kv = vec![
                ("action", s(action)),
                ("files", list(&["*.txt"])),
                ("label", s(action)),
            ];
            if action == "debug" {
                kv.push(("debug", map(vec![("protocol", s("delve"))])));
            }
            map(kv)
        };
        let symbols_only = |pattern: &str| {
            map(vec![
                ("action", s("test")),
                ("files", list(&["*.txt"])),
                ("scope", s("symbols")),
                (
                    "symbols",
                    map(vec![("pattern", s(pattern)), ("args", list(&["{symbol}"]))]),
                ),
            ])
        };
        let p = pkg(
            "p",
            vec![
                ("//p:a", Value::List(vec![file("debug"), file("test")])),
                ("//p:b", symbols_only(r"^b (\S+)$")),
                ("//p:c", file("run")),
                ("//p:d", file("test")),
                ("//p:z", symbols_only(r"^z (\S+)$")),
            ],
        );
        let fa = render_buf("p/f.txt", &p, "x\nz one\nx\nb two\n");
        let got: Vec<(&str, Action)> = fa
            .rows
            .iter()
            .map(|r| (r.addr.as_str(), r.action))
            .collect();
        assert_eq!(
            got,
            [
                ("//p:a", Action::Test),
                ("//p:d", Action::Test),
                ("//p:c", Action::Run),
                ("//p:a", Action::Debug),
                ("//p:z", Action::Test),
                ("//p:b", Action::Test),
            ]
        );
    }

    /// The text is read only when a matched entry has `symbols`.
    #[test]
    fn text_is_read_only_when_an_entry_scans() {
        let missing = Path::new("/nonexistent/heph-annotations-test/f.txt");
        let file = FileRef {
            workspace: "/ws",
            path: "p/f.txt",
        };
        let plain = pkg(
            "p",
            vec![(
                "//p:t",
                map(vec![("action", s("run")), ("files", list(&["*.txt"]))]),
            )],
        );
        let fa = render(&file, Some(&plain), Text::Disk(missing)).unwrap();
        assert_eq!(fa.rows.len(), 1);
        assert_eq!(fa.rows[0].source, Source::Disk);

        let scanning = pkg(
            "p",
            vec![(
                "//p:t",
                map(vec![
                    ("action", s("test")),
                    ("files", list(&["*.txt"])),
                    (
                        "symbols",
                        map(vec![("pattern", s(SYM)), ("args", list(&["{symbol}"]))]),
                    ),
                ]),
            )],
        );
        render(&file, Some(&scanning), Text::Disk(missing)).expect_err("read for the scan");
    }

    /// A buffer over the cap: rows that need the scan are dropped, a file
    /// button that does not is kept with no symbols, and `file_too_large`
    /// is reported once.
    #[test]
    fn too_large_drops_only_what_needs_the_scan() {
        let entry = |scope: &str| {
            map(vec![
                ("action", s("test")),
                ("files", list(&["*.txt"])),
                ("scope", s(scope)),
                (
                    "symbols",
                    map(vec![("pattern", s(SYM)), ("args", list(&["{symbol}"]))]),
                ),
            ])
        };
        let p = pkg(
            "p",
            vec![
                ("//p:both", entry("both")),
                ("//p:sym", entry("symbols")),
                ("//p:sym2", entry("symbols")),
            ],
        );
        let big = vec![b'x'; usize::try_from(MAX_SCAN_FILE_BYTES).unwrap() + 1];
        let fa = render(
            &FileRef {
                workspace: "/ws",
                path: "p/f.txt",
            },
            Some(&p),
            Text::Buffer(&big),
        )
        .unwrap();
        assert_eq!(fa.rows.len(), 1);
        assert_eq!(fa.rows[0].addr, "//p:both");
        assert!(fa.rows[0].symbols.is_empty());
        assert_eq!(
            fa.skipped,
            [Skipped::FileTooLarge {
                path: "p/f.txt".to_string(),
                cap: MAX_SCAN_FILE_BYTES
            }]
        );
    }

    /// The two skips that leave a file with no candidate at all say what
    /// would give it a button, not only what is missing.
    #[test]
    fn empty_handed_skips_say_what_to_do() {
        let none = Skipped::NoPackage {
            path: "p/f.txt".to_string(),
        }
        .describe();
        assert!(
            none.contains("add a BUILD file with a target whose `heph.source` covers it"),
            "{none}"
        );
        let bare = Skipped::NoAnnotatedTargets {
            package: "p".to_string(),
        }
        .describe();
        assert!(
            bare.contains("packages above it are not considered"),
            "{bare}"
        );
        assert!(bare.contains("`_test.go`"), "{bare}");
    }
}
