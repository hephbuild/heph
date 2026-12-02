//! The `heph.source` schema.
//!
//! The value is one entry (a dict) or a list of them. Every refusal names the
//! field, as `heph.source.symbols.pattern` (or `heph.source[1].files` in a
//! list). An unknown `heph.*` key, or an unknown field anywhere in an entry, is
//! a [`Warning`] under [`Mode::Eval`] (BUILD evaluation: a file written for a
//! newer heph still loads) and an error under [`Mode::Strict`] (`heph
//! validate`, the LSP, the resolver) (D16).

use crate::scan::compile_pattern;
use crate::template::{Site, Template};
use crate::{HEPH_PREFIX, SOURCE_KEY};
use anyhow::{Context as _, bail};
use hcore::htvalue::Value;
use regex::Regex;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

/// How strictly to read `heph.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// BUILD evaluation: an unknown `heph.*` key or field warns and is ignored.
    Eval,
    /// `heph validate`, the LSP and the resolver: both are refused.
    Strict,
}

/// An unknown `heph.*` key or field, ignored under [`Mode::Eval`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// Where, e.g. `heph.source.symbols.colour` or `heph.future`.
    pub path: String,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not known to this heph and is ignored; `heph validate` refuses it",
            self.path
        )
    }
}

/// Which button. Serialized as [`Action::as_str`]; ordered as rows sort
/// (`test`, `run`, `debug`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, output_derive::Shape,
)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Test,
    Run,
    Debug,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Run => "run",
            Self::Debug => "debug",
        }
    }
}

/// Where buttons appear. Serialized as [`Scope::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, output_derive::Shape)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    File,
    Symbols,
    Both,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Symbols => "symbols",
            Self::Both => "both",
        }
    }

    /// Whether a file-level button is made.
    pub fn file(self) -> bool {
        matches!(self, Self::File | Self::Both)
    }

    /// Whether symbol buttons are made.
    pub fn symbols(self) -> bool {
        matches!(self, Self::Symbols | Self::Both)
    }
}

/// What the debug server speaks; never an editor's name. Serialized as
/// [`Protocol::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, output_derive::Shape)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Delve,
    #[serde(rename = "v8-inspector")]
    V8Inspector,
    Debugpy,
    Gdbserver,
    Dap,
}

impl Protocol {
    const ALL: [Self; 5] = [
        Self::Delve,
        Self::V8Inspector,
        Self::Debugpy,
        Self::Gdbserver,
        Self::Dap,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delve => "delve",
            Self::V8Inspector => "v8-inspector",
            Self::Debugpy => "debugpy",
            Self::Gdbserver => "gdbserver",
            Self::Dap => "dap",
        }
    }
}

/// How the editor reaches the debug server. Serialized as
/// [`Transport::as_str`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, output_derive::Shape,
)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// The program listens on `127.0.0.1:{port}`.
    #[default]
    Tcp,
    /// The `heph run --raw` process is the server, over stdin and stdout.
    Stdio,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Stdio => "stdio",
        }
    }
}

/// One `debug.path_map` rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMap {
    pub from: Template,
    pub to: Template,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Debug {
    pub protocol: Protocol,
    pub transport: Transport,
    pub path_map: Vec<PathMap>,
}

#[derive(Debug, Clone)]
pub struct Symbols {
    pub label: Option<String>,
    /// The pattern as written.
    pub pattern_source: String,
    /// Compiled, from the bounded cache.
    pub pattern: Arc<Regex>,
    pub args: Vec<Template>,
}

/// One checked `heph.source` entry.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub action: Action,
    /// Package-relative globs, as written.
    pub files: Vec<String>,
    files_glob: Arc<wax::Any<'static>>,
    pub label: Option<String>,
    pub scope: Scope,
    pub args: Vec<Template>,
    /// Sorted by key.
    pub env: BTreeMap<String, Template>,
    pub symbols: Option<Symbols>,
    pub debug: Option<Debug>,
}

impl SourceEntry {
    /// Whether `rel`, a path relative to the target's package (`/`-separated),
    /// matches one of `files`. Case-sensitive on every platform. Whether the
    /// file belongs to a nested child package is the caller's question: a
    /// glob never reaches into one.
    pub fn matches_file(&self, rel: &str) -> bool {
        use wax::Program as _;
        self.files_glob.is_match(rel)
    }

    /// The file button's text: `label`, else the action.
    pub fn file_label(&self) -> &str {
        self.label.as_deref().unwrap_or(self.action.as_str())
    }

    /// A symbol button's text: `symbols.label`, else the action.
    pub fn symbol_label(&self) -> &str {
        self.symbols
            .as_ref()
            .and_then(|s| s.label.as_deref())
            .unwrap_or(self.action.as_str())
    }
}

/// Check every `heph.*` key of an annotation map; every other key is opaque
/// and never read. Returns the warnings [`Mode::Eval`] collected.
pub fn check_annotations<'a>(
    annotations: impl IntoIterator<Item = (&'a String, &'a Value)>,
    mode: Mode,
) -> anyhow::Result<Vec<Warning>> {
    let mut warnings = Vec::new();
    for (key, value) in annotations {
        if key.is_empty() {
            bail!("an annotation key cannot be empty");
        }
        if !key.starts_with(HEPH_PREFIX) {
            continue;
        }
        if key == SOURCE_KEY {
            parse_source(value, mode, &mut warnings)?;
        } else {
            unknown(key.clone(), mode, &mut warnings).with_context(|| {
                format!("`{key}`: unknown key in heph's annotation namespace (known: {SOURCE_KEY})")
            })?;
        }
    }
    Ok(warnings)
}

/// Parse and check a `heph.source` value: one entry or a list of them.
pub fn parse_source(
    value: &Value,
    mode: Mode,
    warnings: &mut Vec<Warning>,
) -> anyhow::Result<Vec<SourceEntry>> {
    match value {
        Value::Map(m) => Ok(vec![parse_entry(m, SOURCE_KEY, mode, warnings)?]),
        Value::List(items) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let path = format!("{SOURCE_KEY}[{i}]");
                match item {
                    Value::Map(m) => parse_entry(m, &path, mode, warnings),
                    other => bail!("{path}: expected a dict, got {}", kind(other)),
                }
            })
            .collect(),
        other => bail!(
            "{SOURCE_KEY}: expected a dict or a list of dicts, got {}",
            kind(other)
        ),
    }
}

/// [`parse_source`] one entry at a time, in [`Mode::Strict`]: the file
/// resolver's reading, where an invalid entry is skipped (`invalid_entry`)
/// and its siblings still count. Each error names its entry
/// (`heph.source[1].files`). A value that is neither a dict nor a list is one
/// error.
pub fn parse_source_entries(value: &Value) -> Vec<anyhow::Result<SourceEntry>> {
    // Strict never warns: an unknown field is that entry's error.
    let mut warnings = Vec::new();
    match value {
        Value::Map(m) => vec![parse_entry(m, SOURCE_KEY, Mode::Strict, &mut warnings)],
        Value::List(items) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let path = format!("{SOURCE_KEY}[{i}]");
                match item {
                    Value::Map(m) => parse_entry(m, &path, Mode::Strict, &mut warnings),
                    other => bail!("{path}: expected a dict, got {}", kind(other)),
                }
            })
            .collect(),
        other => vec![Err(anyhow::anyhow!(
            "{SOURCE_KEY}: expected a dict or a list of dicts, got {}",
            kind(other)
        ))],
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "a string",
        Value::Bool(_) => "a bool",
        Value::Float(_) => "a float",
        Value::Int(_) | Value::Uint(_) => "an int",
        Value::Null() => "None",
        Value::Map(_) => "a dict",
        Value::List(_) => "a list",
    }
}

fn unknown(path: String, mode: Mode, warnings: &mut Vec<Warning>) -> anyhow::Result<()> {
    match mode {
        Mode::Eval => {
            warnings.push(Warning { path });
            Ok(())
        }
        Mode::Strict => bail!("`{path}` is not a field heph knows"),
    }
}

/// Every key of `m` outside `known`, in sorted order.
fn unknown_fields(
    m: &HashMap<String, Value>,
    known: &[&str],
    path: &str,
    mode: Mode,
    warnings: &mut Vec<Warning>,
) -> anyhow::Result<()> {
    let mut extra: Vec<&String> = m.keys().filter(|k| !known.contains(&k.as_str())).collect();
    extra.sort_unstable();
    for k in extra {
        unknown(format!("{path}.{k}"), mode, warnings)?;
    }
    Ok(())
}

/// The field, with `None` read as absent.
fn field<'a>(m: &'a HashMap<String, Value>, key: &str) -> Option<&'a Value> {
    m.get(key).filter(|v| !matches!(v, Value::Null()))
}

fn opt_str<'a>(
    m: &'a HashMap<String, Value>,
    key: &str,
    path: &str,
) -> anyhow::Result<Option<&'a str>> {
    match field(m, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => bail!("{path}.{key}: expected a string, got {}", kind(other)),
    }
}

fn req_str<'a>(m: &'a HashMap<String, Value>, key: &str, path: &str) -> anyhow::Result<&'a str> {
    opt_str(m, key, path)?.with_context(|| format!("{path}.{key}: required"))
}

fn str_list<'a>(
    m: &'a HashMap<String, Value>,
    key: &str,
    path: &str,
) -> anyhow::Result<Option<Vec<&'a str>>> {
    match field(m, key) {
        None => Ok(None),
        Some(Value::List(items)) => items
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Value::String(s) => Ok(s.as_str()),
                other => bail!("{path}.{key}[{i}]: expected a string, got {}", kind(other)),
            })
            .collect::<anyhow::Result<Vec<_>>>()
            .map(Some),
        Some(other) => bail!(
            "{path}.{key}: expected a list of strings, got {}",
            kind(other)
        ),
    }
}

fn templates(
    items: &[&str],
    path: &str,
    site: Site,
    has_pattern: bool,
    stdio: bool,
) -> anyhow::Result<Vec<Template>> {
    items
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let t = Template::parse(s).with_context(|| format!("{path}[{i}]"))?;
            t.check(site, has_pattern, stdio)
                .with_context(|| format!("{path}[{i}]"))?;
            Ok(t)
        })
        .collect()
}

fn one_of<T: Copy>(s: &str, choices: &[(&str, T)], path: &str) -> anyhow::Result<T> {
    if let Some((_, v)) = choices.iter().find(|(name, _)| *name == s) {
        return Ok(*v);
    }
    let names: Vec<String> = choices.iter().map(|(n, _)| format!("{n:?}")).collect();
    bail!("{path}: {s:?} is not one of {}", names.join(", "))
}

fn parse_entry(
    m: &HashMap<String, Value>,
    path: &str,
    mode: Mode,
    warnings: &mut Vec<Warning>,
) -> anyhow::Result<SourceEntry> {
    unknown_fields(
        m,
        &[
            "action", "files", "label", "scope", "args", "env", "symbols", "debug",
        ],
        path,
        mode,
        warnings,
    )?;

    let action = one_of(
        req_str(m, "action", path)?,
        &[
            ("test", Action::Test),
            ("run", Action::Run),
            ("debug", Action::Debug),
        ],
        &format!("{path}.action"),
    )?;

    let files = str_list(m, "files", path)?.with_context(|| format!("{path}.files: required"))?;
    if files.is_empty() {
        bail!("{path}.files: needs at least one glob");
    }
    let files_glob = compile_files(&files, &format!("{path}.files"))?;

    let label = opt_str(m, "label", path)?.map(str::to_string);

    let debug = match field(m, "debug") {
        None => None,
        Some(Value::Map(d)) => Some(parse_debug(d, &format!("{path}.debug"), mode, warnings)?),
        Some(other) => bail!("{path}.debug: expected a dict, got {}", kind(other)),
    };
    match (action, &debug) {
        (Action::Debug, None) => {
            bail!("{path}.debug.protocol: required when `action` is \"debug\"")
        }
        (Action::Test | Action::Run, Some(_)) => {
            bail!("{path}.debug: only an entry whose `action` is \"debug\" takes `debug`")
        }
        _ => {}
    }
    let stdio = debug
        .as_ref()
        .is_some_and(|d| d.transport == Transport::Stdio);

    let symbols = match field(m, "symbols") {
        None => None,
        Some(Value::Map(s)) => Some(parse_symbols(
            s,
            &format!("{path}.symbols"),
            stdio,
            mode,
            warnings,
        )?),
        Some(other) => bail!("{path}.symbols: expected a dict, got {}", kind(other)),
    };

    let scope = match opt_str(m, "scope", path)? {
        None if symbols.is_some() => Scope::Both,
        None => Scope::File,
        Some(s) => one_of(
            s,
            &[
                ("file", Scope::File),
                ("symbols", Scope::Symbols),
                ("both", Scope::Both),
            ],
            &format!("{path}.scope"),
        )?,
    };
    if scope.symbols() && symbols.is_none() {
        bail!("{path}.scope: {:?} needs `symbols`", scope.as_str());
    }

    let args = templates(
        &str_list(m, "args", path)?.unwrap_or_default(),
        &format!("{path}.args"),
        Site::FileArgs,
        symbols.is_some(),
        stdio,
    )?;

    let env = match field(m, "env") {
        None => BTreeMap::new(),
        Some(Value::Map(e)) => parse_env(e, &format!("{path}.env"), stdio)?,
        Some(other) => bail!(
            "{path}.env: expected a dict of strings, got {}",
            kind(other)
        ),
    };

    Ok(SourceEntry {
        action,
        files: files.into_iter().map(str::to_string).collect(),
        files_glob,
        label,
        scope,
        args,
        env,
        symbols,
        debug,
    })
}

/// The `files` globs, compiled with wax as `heph.fs.glob` compiles them. No
/// absolute path and no `..` component: a glob is package-relative.
fn compile_files(files: &[&str], path: &str) -> anyhow::Result<Arc<wax::Any<'static>>> {
    let globs = files
        .iter()
        .enumerate()
        .map(|(i, g)| {
            if g.is_empty() {
                bail!("{path}[{i}]: a glob cannot be empty");
            }
            if g.starts_with('/') {
                bail!("{path}[{i}]: {g:?} is absolute; `files` is relative to the package");
            }
            if g.split('/').any(|c| c == "..") {
                bail!("{path}[{i}]: {g:?} has a `..` component; `files` stays inside the package");
            }
            wax::Glob::new(g)
                .map(wax::Glob::into_owned)
                .with_context(|| format!("{path}[{i}]: invalid glob {g:?}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Arc::new(
        wax::any(globs).with_context(|| format!("{path}: compiling the globs"))?,
    ))
}

fn parse_symbols(
    m: &HashMap<String, Value>,
    path: &str,
    stdio: bool,
    mode: Mode,
    warnings: &mut Vec<Warning>,
) -> anyhow::Result<Symbols> {
    unknown_fields(m, &["label", "pattern", "args"], path, mode, warnings)?;
    let pattern_source = req_str(m, "pattern", path)?;
    let pattern = compile_pattern(pattern_source).with_context(|| format!("{path}.pattern"))?;
    let args = str_list(m, "args", path)?.with_context(|| format!("{path}.args: required"))?;
    Ok(Symbols {
        label: opt_str(m, "label", path)?.map(str::to_string),
        pattern_source: pattern_source.to_string(),
        pattern,
        args: templates(
            &args,
            &format!("{path}.args"),
            Site::SymbolArgs,
            true,
            stdio,
        )?,
    })
}

fn parse_debug(
    m: &HashMap<String, Value>,
    path: &str,
    mode: Mode,
    warnings: &mut Vec<Warning>,
) -> anyhow::Result<Debug> {
    unknown_fields(
        m,
        &["protocol", "transport", "path_map"],
        path,
        mode,
        warnings,
    )?;
    let protocols: Vec<(&str, Protocol)> = Protocol::ALL.iter().map(|p| (p.as_str(), *p)).collect();
    let protocol = one_of(
        req_str(m, "protocol", path)?,
        &protocols,
        &format!("{path}.protocol"),
    )?;
    let transport = match opt_str(m, "transport", path)? {
        None => Transport::default(),
        Some(t) => one_of(
            t,
            &[("tcp", Transport::Tcp), ("stdio", Transport::Stdio)],
            &format!("{path}.transport"),
        )?,
    };
    let path_map = match field(m, "path_map") {
        None => Vec::new(),
        Some(Value::List(items)) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let at = format!("{path}.path_map[{i}]");
                let Value::Map(pm) = item else {
                    bail!("{at}: expected a dict {{from, to}}, got {}", kind(item));
                };
                unknown_fields(pm, &["from", "to"], &at, mode, warnings)?;
                let one = |key: &str| -> anyhow::Result<Template> {
                    let s = req_str(pm, key, &at)?;
                    let t = Template::parse(s).with_context(|| format!("{at}.{key}"))?;
                    t.check(Site::PathMap, false, false)
                        .with_context(|| format!("{at}.{key}"))?;
                    Ok(t)
                };
                Ok(PathMap {
                    from: one("from")?,
                    to: one("to")?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        Some(other) => bail!("{path}.path_map: expected a list, got {}", kind(other)),
    };
    Ok(Debug {
        protocol,
        transport,
        path_map,
    })
}

fn parse_env(
    m: &HashMap<String, Value>,
    path: &str,
    stdio: bool,
) -> anyhow::Result<BTreeMap<String, Template>> {
    let mut out = BTreeMap::new();
    // In name order, so that of several bad entries the error always names the
    // same one: a `HashMap`'s order differs from one run to the next.
    let mut entries: Vec<_> = m.iter().collect();
    entries.sort_unstable_by_key(|(k, _)| *k);
    for (k, v) in entries {
        if k.is_empty() || k.contains('=') || k.contains('\0') {
            bail!("{path}: {k:?} is not an environment variable name");
        }
        if k.starts_with("HEPH_") {
            bail!("{path}.{k}: a `HEPH_*` variable configures heph itself and is refused");
        }
        let Value::String(s) = v else {
            bail!("{path}.{k}: expected a string, got {}", kind(v));
        };
        let t = Template::parse(s).with_context(|| format!("{path}.{k}"))?;
        t.check(Site::Env, false, stdio)
            .with_context(|| format!("{path}.{k}"))?;
        out.insert(k.clone(), t);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn list(vs: &[&str]) -> Value {
        Value::List(vs.iter().map(|v| s(v)).collect())
    }

    fn map(kv: Vec<(&str, Value)>) -> Value {
        Value::Map(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    const GO: &str = r"^func ((?:Test|Benchmark|Fuzz)(?:[A-Z0-9_]\w*)?)\(";

    fn base() -> Vec<(&'static str, Value)> {
        vec![("action", s("test")), ("files", list(&["*_test.go"]))]
    }

    fn with(extra: Vec<(&'static str, Value)>) -> Value {
        let mut kv = base();
        for (k, v) in extra {
            kv.retain(|(bk, _)| *bk != k);
            kv.push((k, v));
        }
        map(kv)
    }

    fn without(key: &str) -> Value {
        map(base().into_iter().filter(|(k, _)| *k != key).collect())
    }

    fn symbols(args: &[&str]) -> Value {
        map(vec![("pattern", s(GO)), ("args", list(args))])
    }

    fn debug(kv: Vec<(&'static str, Value)>) -> Value {
        map(kv)
    }

    fn parse(v: &Value, mode: Mode) -> anyhow::Result<(Vec<SourceEntry>, Vec<Warning>)> {
        let mut w = Vec::new();
        let e = parse_source(v, mode, &mut w)?;
        Ok((e, w))
    }

    /// `heph_source_schema`: every refusal, each naming the field.
    #[test]
    fn heph_source_schema() {
        let debug_action = |d: Value| with(vec![("action", s("debug")), ("debug", d)]);
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "no action",
                without("action"),
                "heph.source.action: required",
            ),
            (
                "unknown action",
                with(vec![("action", s("bench"))]),
                "heph.source.action",
            ),
            ("no files", without("files"), "heph.source.files: required"),
            (
                "empty files",
                with(vec![("files", list(&[]))]),
                "heph.source.files",
            ),
            (
                "dotdot glob",
                with(vec![("files", list(&["../x.go"]))]),
                "heph.source.files[0]",
            ),
            (
                "inner dotdot",
                with(vec![("files", list(&["a/../b.go"]))]),
                "`..`",
            ),
            (
                "absolute glob",
                with(vec![("files", list(&["/abs/*.go"]))]),
                "absolute",
            ),
            (
                "invalid regex",
                with(vec![(
                    "symbols",
                    map(vec![("pattern", s("(x")), ("args", list(&[]))]),
                )]),
                "heph.source.symbols.pattern",
            ),
            (
                "oversized regex",
                with(vec![(
                    "symbols",
                    map(vec![
                        ("pattern", s(r"(\w{1000}){1000}")),
                        ("args", list(&[])),
                    ]),
                )]),
                "heph.source.symbols.pattern",
            ),
            (
                "no capture group",
                with(vec![(
                    "symbols",
                    map(vec![("pattern", s(r"^func Test\w+")), ("args", list(&[]))]),
                )]),
                "no capture group",
            ),
            (
                "symbols without args",
                with(vec![("symbols", map(vec![("pattern", s(GO))]))]),
                "heph.source.symbols.args: required",
            ),
            (
                "unknown placeholder",
                with(vec![("args", list(&["{nope}"]))]),
                "heph.source.args[0]",
            ),
            (
                "lone brace",
                with(vec![("args", list(&["{"]))]),
                "heph.source.args[0]",
            ),
            (
                "lone close brace",
                with(vec![("args", list(&["}"]))]),
                "lone `}`",
            ),
            (
                "file_symbols_re without pattern",
                with(vec![("args", list(&["{file_symbols_re}"]))]),
                "needs `symbols.pattern`",
            ),
            (
                "symbol in file args",
                with(vec![
                    ("args", list(&["{symbol}"])),
                    ("symbols", symbols(&[])),
                ]),
                "heph.source.args[0]",
            ),
            (
                "symbol_re in file args",
                with(vec![
                    ("args", list(&["{symbol_re}"])),
                    ("symbols", symbols(&[])),
                ]),
                "only in `symbols.args`",
            ),
            (
                "file_symbols_re in symbols.args",
                with(vec![("symbols", symbols(&["{file_symbols_re}"]))]),
                "heph.source.symbols.args[0]",
            ),
            (
                "port with another placeholder",
                with(vec![("symbols", symbols(&["{port}{symbol}"]))]),
                "no other placeholder",
            ),
            (
                "port with escape",
                with(vec![("args", list(&["{{{port}"]))]),
                "no other placeholder",
            ),
            (
                "port in path_map",
                debug_action(debug(vec![
                    ("protocol", s("delve")),
                    (
                        "path_map",
                        Value::List(vec![map(vec![("from", s("{port}")), ("to", s("/x"))])]),
                    ),
                ])),
                "heph.source.debug.path_map[0].from",
            ),
            (
                "debug without protocol",
                with(vec![("action", s("debug"))]),
                "heph.source.debug.protocol: required",
            ),
            (
                "debug dict without protocol",
                debug_action(debug(vec![])),
                "heph.source.debug.protocol: required",
            ),
            (
                "unknown protocol",
                debug_action(debug(vec![("protocol", s("vscode"))])),
                "heph.source.debug.protocol",
            ),
            (
                "debug on a non-debug action",
                with(vec![("debug", debug(vec![("protocol", s("delve"))]))]),
                "heph.source.debug",
            ),
            (
                "non-string env",
                with(vec![("env", map(vec![("A", Value::Int(1))]))]),
                "heph.source.env.A",
            ),
            (
                "HEPH_ env",
                with(vec![("env", map(vec![("HEPH_HOME", s("x"))]))]),
                "HEPH_",
            ),
            (
                "stdio refuses port",
                debug_action(debug(vec![
                    ("protocol", s("dap")),
                    ("transport", s("stdio")),
                ])),
                "",
            ),
            (
                "scope symbols without symbols",
                with(vec![("scope", s("symbols"))]),
                "heph.source.scope",
            ),
            ("not a dict", s("x"), "heph.source"),
            (
                "list item not a dict",
                Value::List(vec![with(vec![]), s("x")]),
                "heph.source[1]",
            ),
            (
                "files not strings",
                with(vec![("files", Value::List(vec![Value::Int(1)]))]),
                "heph.source.files[0]",
            ),
        ];
        for (name, v, want) in cases {
            if name == "stdio refuses port" {
                // `heph_source_stdio_refuses_port`: `{port}` anywhere in a
                // stdio entry.
                for v in [
                    with(vec![
                        ("action", s("debug")),
                        (
                            "debug",
                            debug(vec![("protocol", s("dap")), ("transport", s("stdio"))]),
                        ),
                        ("args", list(&["{port}"])),
                    ]),
                    with(vec![
                        ("action", s("debug")),
                        (
                            "debug",
                            debug(vec![("protocol", s("dap")), ("transport", s("stdio"))]),
                        ),
                        ("env", map(vec![("P", s("{port}"))])),
                    ]),
                    with(vec![
                        ("action", s("debug")),
                        (
                            "debug",
                            debug(vec![("protocol", s("dap")), ("transport", s("stdio"))]),
                        ),
                        ("symbols", symbols(&["{port}"])),
                    ]),
                ] {
                    let err = parse(&v, Mode::Strict).expect_err(name);
                    assert!(format!("{err:#}").contains("stdio"), "{name}: {err:#}");
                }
                continue;
            }
            let err = parse(&v, Mode::Strict).expect_err(name);
            let err = format!("{err:#}");
            assert!(err.contains(want), "{name}: {err}");
            // A refusal is a refusal at evaluation too: only unknown fields warn.
            assert!(parse(&v, Mode::Eval).is_err(), "{name} at eval");
        }
    }

    /// Of several bad `env` entries, the error names the first by name, every
    /// time. Each map is built afresh, so each has its own `HashMap` order:
    /// unsorted, 20 runs agreeing by chance is (1/3)^19.
    #[test]
    fn env_error_names_the_first_bad_key() {
        for _ in 0..20 {
            let v = with(vec![(
                "env",
                map(vec![
                    ("Z", Value::Int(1)),
                    ("HEPH_X", s("x")),
                    ("A=", s("x")),
                ]),
            )]);
            let err = format!("{:#}", parse(&v, Mode::Strict).expect_err("bad env"));
            assert!(err.contains("\"A=\" is not an environment"), "{err}");
        }
    }

    /// `heph_source_schema_accepts`.
    #[test]
    fn heph_source_schema_accepts() {
        for p in Protocol::ALL {
            for t in ["tcp", "stdio"] {
                let v = with(vec![
                    ("action", s("debug")),
                    (
                        "debug",
                        map(vec![("protocol", s(p.as_str())), ("transport", s(t))]),
                    ),
                ]);
                let (e, _) = parse(&v, Mode::Strict).unwrap();
                let d = e[0].debug.as_ref().unwrap();
                assert_eq!(d.protocol, p);
                assert_eq!(d.transport.as_str(), t);
            }
        }
        let (e, _) = parse(&with(vec![]), Mode::Strict).unwrap();
        assert_eq!(e[0].scope, Scope::File);
        assert_eq!(e[0].file_label(), "test");
        let (e, _) = parse(
            &with(vec![("symbols", symbols(&["^{symbol}$"]))]),
            Mode::Strict,
        )
        .unwrap();
        assert_eq!(e[0].scope, Scope::Both);
        assert_eq!(e[0].symbol_label(), "test");
        for sc in ["file", "symbols", "both"] {
            let v = with(vec![("scope", s(sc)), ("symbols", symbols(&[]))]);
            assert_eq!(parse(&v, Mode::Strict).unwrap().0[0].scope.as_str(), sc);
        }
        let two = Value::List(vec![with(vec![]), with(vec![("action", s("run"))])]);
        assert_eq!(parse(&two, Mode::Strict).unwrap().0.len(), 2);
        let pm = with(vec![
            ("action", s("debug")),
            (
                "debug",
                map(vec![
                    ("protocol", s("debugpy")),
                    (
                        "path_map",
                        Value::List(vec![map(vec![
                            ("from", s("/app")),
                            ("to", s("{workspace}/py")),
                        ])]),
                    ),
                ]),
            ),
        ]);
        let (e, _) = parse(&pm, Mode::Strict).unwrap();
        assert_eq!(e[0].debug.as_ref().unwrap().path_map.len(), 1);
        // `None` reads as absent.
        let (e, _) = parse(
            &with(vec![("label", Value::Null()), ("env", Value::Null())]),
            Mode::Strict,
        )
        .unwrap();
        assert!(e[0].label.is_none() && e[0].env.is_empty());
        // `{{port}}`, env with `{port}`, the spec's Go example.
        let go = with(vec![
            ("action", s("debug")),
            ("files", list(&["charge_test.go", "refund_test.go"])),
            (
                "args",
                list(&["--listen=127.0.0.1:{port}", "--", "-test.v", "{{port}}"]),
            ),
            ("env", map(vec![("DLV_PORT", s("{port}"))])),
            (
                "symbols",
                map(vec![
                    ("label", s("debug test")),
                    ("pattern", s(GO)),
                    (
                        "args",
                        list(&["--listen=127.0.0.1:{port}", "--", "-test.run", "^{symbol}$"]),
                    ),
                ]),
            ),
            ("debug", map(vec![("protocol", s("delve"))])),
        ]);
        let (e, w) = parse(&go, Mode::Strict).unwrap();
        assert!(w.is_empty());
        assert!(e[0].matches_file("charge_test.go"));
        assert!(!e[0].matches_file("charge.go"));
    }

    #[test]
    fn unknown_fields_warn_at_eval_and_are_refused_strictly() {
        let v = with(vec![
            ("colour", s("red")),
            (
                "symbols",
                map(vec![
                    ("pattern", s(GO)),
                    ("args", list(&[])),
                    ("nested", s("x")),
                ]),
            ),
        ]);
        let (e, w) = parse(&v, Mode::Eval).unwrap();
        assert_eq!(e.len(), 1);
        let paths: Vec<&str> = w.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["heph.source.colour", "heph.source.symbols.nested"]
        );
        let err = parse(&v, Mode::Strict).expect_err("strict");
        assert!(format!("{err:#}").contains("heph.source.colour"), "{err:#}");
    }

    #[test]
    fn check_annotations_namespaces() {
        let ann: BTreeMap<String, Value> = [
            (
                "team.owner".to_string(),
                map(vec![("x", Value::Float(1.5))]),
            ),
            ("heph.future".to_string(), s("x")),
            ("heph.source".to_string(), with(vec![])),
        ]
        .into_iter()
        .collect();
        let w = check_annotations(&ann, Mode::Eval).unwrap();
        assert_eq!(
            w,
            vec![Warning {
                path: "heph.future".to_string()
            }]
        );
        let err = check_annotations(&ann, Mode::Strict).expect_err("strict");
        assert!(format!("{err:#}").contains("heph.future"), "{err:#}");
        let opaque: BTreeMap<String, Value> = [("team.owner".to_string(), s("@pay"))]
            .into_iter()
            .collect();
        assert!(check_annotations(&opaque, Mode::Strict).unwrap().is_empty());
        let bad: BTreeMap<String, Value> = [("heph.source".to_string(), without("files"))]
            .into_iter()
            .collect();
        check_annotations(&bad, Mode::Eval).expect_err("a bad heph.source fails at eval");
        let empty: BTreeMap<String, Value> = [(String::new(), s("x"))].into_iter().collect();
        check_annotations(&empty, Mode::Eval).expect_err("an empty key");
    }

    /// Part of `inspect_file_paths`: what the glob alone decides.
    #[test]
    fn files_globs() {
        let entry = |files: &[&str]| {
            parse(&with(vec![("files", list(files))]), Mode::Strict)
                .unwrap()
                .0
                .remove(0)
        };
        let e = entry(&["**/*.go"]);
        assert!(e.matches_file("a/b/c.go"));
        assert!(e.matches_file("c.go"));
        // Case-sensitive everywhere.
        assert!(!entry(&["charge_test.go"]).matches_file("Charge_test.go"));
        // A provider's escaped literal matches that file only.
        let lit = entry(&[r"a\[1\]\{x\}\*.go"]);
        assert!(lit.matches_file("a[1]{x}*.go"));
        assert!(!lit.matches_file("a1x.go"));
        let alt = entry(&["{a,b}.go"]);
        assert!(alt.matches_file("a.go") && alt.matches_file("b.go") && !alt.matches_file("c.go"));
    }

    /// The resolver's reading: one bad entry is that entry's error, named by
    /// its index, and its siblings still parse; strict about unknown fields.
    #[test]
    fn entries_fail_one_at_a_time() {
        let good = with(vec![]);
        let newer = with(vec![("future", s("x"))]);
        let v = Value::List(vec![good.clone(), without("files"), s("nope"), newer]);
        let got: Vec<Result<Action, String>> = parse_source_entries(&v)
            .into_iter()
            .map(|r| r.map(|e| e.action).map_err(|e| format!("{e:#}")))
            .collect();
        assert_eq!(got[0], Ok(Action::Test));
        assert!(
            got[1]
                .as_ref()
                .unwrap_err()
                .contains("heph.source[1].files"),
            "{got:?}"
        );
        assert!(
            got[2].as_ref().unwrap_err().contains("heph.source[2]"),
            "{got:?}"
        );
        assert!(
            got[3]
                .as_ref()
                .unwrap_err()
                .contains("heph.source[3].future"),
            "{got:?}"
        );
        assert_eq!(got.len(), 4);

        let one = parse_source_entries(&good);
        assert_eq!(one.len(), 1);
        one[0].as_ref().unwrap();
        let whole = parse_source_entries(&s("x"));
        assert_eq!(whole.len(), 1);
        assert!(format!("{:#}", whole[0].as_ref().unwrap_err()).contains("heph.source"));
    }

    /// The JSON names are the schema's names, `v8-inspector` included.
    #[test]
    fn serialized_names_are_the_schema_names() {
        fn json(v: impl serde::Serialize) -> String {
            serde_json::to_string(&v).unwrap()
        }
        for a in [Action::Test, Action::Run, Action::Debug] {
            assert_eq!(json(a), format!("\"{}\"", a.as_str()));
        }
        for sc in [Scope::File, Scope::Symbols, Scope::Both] {
            assert_eq!(json(sc), format!("\"{}\"", sc.as_str()));
        }
        for p in Protocol::ALL {
            assert_eq!(json(p), format!("\"{}\"", p.as_str()));
        }
        for t in [Transport::Tcp, Transport::Stdio] {
            assert_eq!(json(t), format!("\"{}\"", t.as_str()));
        }
    }
}
