//! Editor-shaped end-to-end tests for the BUILD-file language server.
//!
//! Each test starts the real server over an in-memory connection, sends
//! `initialize` and `didOpen` exactly as an editor would, then a request at a
//! position, and asserts on the JSON the editor receives. Fixtures mark the
//! cursor with `│`, so no column is ever counted by hand; every receive is a
//! bounded `recv_timeout`, so a hang fails the test instead of stalling CI.
//!
//! The registry is a [`FakeEngine`]: two drivers with distinct fields, one
//! provider with a state schema, and one plugin function. Resolutions (the
//! site, the reason an answer is empty, what a present answer could not do)
//! are read through the test-support `heph/explain` request, the same
//! classification `heph tool build-lsp --explain` prints.
#![expect(
    clippy::string_slice,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_in_result,
    reason = "a test harness: a bad index or an unexpected case is a failed test"
)]

use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::driver::{DriverField, DriverSchema};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, PluginFn, PluginFnDef,
};
use hplugin::lsp::{
    At, FileTargetsAnswer, FileTargetsError, FileTargetsQuery, ListedTarget, LspEngine, Row,
    row_json,
};
use hplugin::provider::Provider as _;
use hplugin::provider::{MetaDecl, StateField, StateSchema, TargetMeta};
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use plugin_buildfile::pluginbuildfile::scripted::{FileError, PluginFiles, ScriptedPlugin};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

include!("fixtures/lsp_fixtures.rs");

/// How long any single receive may take before the test fails as a hang.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The cursor marker in fixtures.
const CURSOR: char = '│';

// ---------------------------------------------------------------------------
// The registry.
// ---------------------------------------------------------------------------

/// Holds the registry snapshot back until opened, so a test can observe the
/// server while providers are still loading.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn release(&self) {
        *self.open.lock().expect("gate lock") = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut open = self.open.lock().expect("gate lock");
        while !*open {
            open = self.cv.wait(open).expect("gate wait");
        }
    }
}

struct FakeEngine {
    root: PathBuf,
    registry: Arc<FunctionRegistry>,
    gate: Option<Arc<Gate>>,
    /// The buildfile plugin's `options:`.
    buildfile: hplugin::config::Options,
    /// What the engine lists besides the BUILD files, and how often it was
    /// asked.
    listed: Arc<Listed>,
    /// What the engine resolves as a file's attached targets and lists as
    /// metas, and what it was asked.
    attached: Arc<Attached>,
    /// What it answers as its local plugin paths.
    plugin_paths: Vec<PathBuf>,
}

/// The fake's attached targets: canned resolver rows per file, canned metas
/// per listed target, and a log of every call that reached it.
#[derive(Default)]
struct Attached {
    /// Root-relative file → the rows `file_targets` answers for it.
    rows: Mutex<std::collections::BTreeMap<String, Vec<Row>>>,
    /// Every `file_targets` query, in order: what text reached the resolver.
    queries: Mutex<Vec<FileTargetsQuery>>,
    /// While set and closed, `file_targets` blocks on it (a cold listing).
    gate: Mutex<Option<Arc<Gate>>>,
    /// Answer every `file_targets` with this failure instead.
    fail: Mutex<Option<Fail>>,
    /// Package → target name → the meta `list_targets_meta` gives it.
    metas: Mutex<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, Arc<TargetMeta>>>,
    >,
    /// Every `invalidate_changed` argument, in order.
    invalidated: Mutex<Vec<String>>,
    /// How many `invalidate_all_packages` calls reached it.
    invalidated_all: std::sync::atomic::AtomicUsize,
}

#[derive(Clone, Copy)]
enum Fail {
    /// A bug in the resolver: the thread answering dies.
    Panic,
    /// The request's fault: `InvalidParams`.
    Refused,
    /// The engine's: `RequestFailed`.
    Failed,
}

impl Attached {
    fn set_rows(&self, file: &str, rows: Vec<Row>) {
        self.rows
            .lock()
            .expect("attached lock")
            .insert(file.to_string(), rows);
    }

    fn set_meta(&self, package: &str, name: &str, meta: Arc<TargetMeta>) {
        self.metas
            .lock()
            .expect("attached lock")
            .entry(package.to_string())
            .or_default()
            .insert(name.to_string(), meta);
    }

    fn set_fail(&self, fail: Option<Fail>) {
        *self.fail.lock().expect("attached lock") = fail;
    }

    /// Block `file_targets` until the returned gate is released.
    fn gate(&self) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        *self.gate.lock().expect("attached lock") = Some(Arc::clone(&gate));
        gate
    }

    fn queries(&self) -> Vec<FileTargetsQuery> {
        self.queries.lock().expect("attached lock").clone()
    }

    fn invalidated(&self) -> Vec<String> {
        self.invalidated.lock().expect("attached lock").clone()
    }

    fn invalidated_all(&self) -> usize {
        self.invalidated_all
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait (bounded) until `n` queries reached the resolver.
    fn wait_queries(&self, n: usize) -> Vec<FileTargetsQuery> {
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            let queries = self.queries();
            if queries.len() >= n {
                return queries;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{n} file_targets queries expected, {} arrived",
                queries.len()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The fake's listing: the BUILD files under the root, as a real buildfile
/// provider lists them, plus targets another provider would list.
#[derive(Default)]
struct Listed {
    /// Package → target names listed in it besides its BUILD files' targets.
    /// A package here is listed whether or not it has a BUILD file.
    extra: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
    /// `list_packages` calls.
    package_calls: AtomicUsize,
    /// `list_targets` calls.
    target_calls: AtomicUsize,
    /// Packages whose listing fails.
    failing: Mutex<Vec<String>>,
}

impl Listed {
    fn add(&self, package: &str, names: &[&str]) {
        self.extra
            .lock()
            .expect("listed lock")
            .entry(package.to_string())
            .or_default()
            .extend(names.iter().map(|n| n.to_string()));
    }

    fn extra_packages(&self) -> Vec<String> {
        let extra = self.extra.lock().expect("listed lock");
        extra.keys().cloned().collect()
    }

    fn extra_targets(&self, package: &str) -> Vec<String> {
        let extra = self.extra.lock().expect("listed lock");
        extra.get(package).cloned().unwrap_or_default()
    }

    fn fails(&self, package: &str) -> bool {
        let failing = self.failing.lock().expect("listed lock");
        failing.iter().any(|p| p == package)
    }

    fn target_calls(&self) -> usize {
        self.target_calls.load(Ordering::SeqCst)
    }
}

impl FakeEngine {
    /// A fresh buildfile provider over the root, so every listing reads the
    /// disk as it is now: the fixtures write files after the server starts.
    fn buildfile_provider(&self) -> plugin_buildfile::pluginbuildfile::Provider {
        let schemas: hplugin::driver::DriverSchemas = ["exec", "go_binary"]
            .into_iter()
            .filter_map(|name| Some((name.to_string(), self.driver_schema(name)?)))
            .collect();
        let mut provider = plugin_buildfile::pluginbuildfile::Provider::new(
            self.root.clone(),
            tokio::runtime::Handle::current(),
            hplugin::function::FunctionSlot::sealed(&self.registry),
        )
        .with_function_registry(Arc::clone(&self.registry))
        .with_drivers(plugin_buildfile::pluginbuildfile::DriverSource::fixed(
            schemas,
        ));
        provider.build_file_patterns =
            plugin_buildfile::pluginbuildfile::build_file_patterns_from_options(&self.buildfile)
                .expect("buildfile patterns");
        provider
    }

    fn wait_for_gate(&self) {
        if let Some(gate) = &self.gate {
            gate.wait();
        }
    }
}

struct JoinFn;

#[async_trait::async_trait]
impl PluginFn for JoinFn {
    async fn call(&self, _ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let parts: Vec<String> = args
            .positional
            .iter()
            .filter_map(|v| match v {
                hcore::htvalue::Value::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        Ok(hcore::htvalue::Value::String(parts.join("/")).into())
    }
}

fn registry() -> Arc<FunctionRegistry> {
    Arc::new(base_registry())
}

/// Where the Starlark plugin `node` lives in the workspace: its one asset,
/// `src`, is this directory (a `local` tree).
const NODE_PLUGIN_DIR: &str = "plugins/node";
const NODE_MANIFEST: &str = "plugins/node/plugin.json";

/// The `node` plugin's files: `src/functions.star` exports `app` (its `def`
/// on line 2, 0-based), which loads a helper from `src/lib/util.star`
/// through `//` (the plugin root) under a private alias.
const NODE_ENTRY: &str = "load(\"//src/lib/util.star\", _label = \"label\")\n\ndef app(name: str, port: int = 8080):\n    \"\"\"Declare a node app.\"\"\"\n    target(name = _label(name), driver = \"exec\", cmd = \"node\")\n";
const NODE_UTIL: &str = "def label(name):\n    return name + \"-app\"\n";

/// The `node` plugin's `src` asset over a directory, as the engine's held
/// tree reads a `local` one.
struct DirFiles(PathBuf);

impl DirFiles {
    fn file(&self, path: &str) -> Option<PathBuf> {
        path.strip_prefix("src/").map(|rel| self.0.join(rel))
    }
}

impl PluginFiles for DirFiles {
    fn read(&self, path: &str) -> Result<String, FileError> {
        let file = self.file(path).ok_or_else(|| FileError::NotStartup {
            asset: path.split('/').next().unwrap_or(path).to_owned(),
        })?;
        std::fs::read_to_string(file).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => FileError::Missing,
            _ => FileError::Other(e.into()),
        })
    }

    fn locate(&self, path: &str) -> Option<PathBuf> {
        self.file(path)
    }
}

/// [`registry`] plus the Starlark plugin `node`, its files written under
/// [`NODE_PLUGIN_DIR`] of `root`.
fn registry_with_node(root: &Path) -> Arc<FunctionRegistry> {
    let dir = root.join(NODE_PLUGIN_DIR);
    std::fs::create_dir_all(dir.join("lib")).expect("mkdir plugin");
    std::fs::write(dir.join("functions.star"), NODE_ENTRY).expect("write entry");
    std::fs::write(dir.join("lib/util.star"), NODE_UTIL).expect("write util");
    node_registry(root).expect("node parses")
}

/// [`base_registry`] plus the Starlark plugin `node`, parsed from its files
/// under [`NODE_PLUGIN_DIR`] of `root` as they are on disk now.
fn node_registry(root: &Path) -> anyhow::Result<Arc<FunctionRegistry>> {
    let files = DirFiles(root.join(NODE_PLUGIN_DIR));
    let plugin = Arc::new(ScriptedPlugin::parse(
        "node",
        "1.0.0",
        "src/functions.star",
        &files,
    )?);
    let mut registry = base_registry();
    registry.insert("node", plugin.function_defs())?;
    Ok(Arc::new(registry))
}

fn base_registry() -> FunctionRegistry {
    let mut registry = FunctionRegistry::default();
    registry
        .insert(
            "fs",
            vec![PluginFnDef {
                name: "join".to_string(),
                signature: FnSignature {
                    positional: vec![
                        Param::required("a", ParamType::String),
                        Param::required("b", ParamType::String),
                    ],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: "Join two path segments.".to_string(),
                func: Arc::new(JoinFn),
            }],
        )
        .expect("insert fs.join");
    registry
}

fn field(name: &str, ty: ParamType, doc: &str, required: bool) -> DriverField {
    DriverField {
        name: name.to_string(),
        ty,
        doc: doc.to_string(),
        required,
        deferred: false,
    }
}

impl LspEngine for FakeEngine {
    fn root(&self) -> &Path {
        &self.root
    }
    fn function_registry(&self) -> Arc<FunctionRegistry> {
        Arc::clone(&self.registry)
    }
    fn driver_schema(&self, name: &str) -> Option<DriverSchema> {
        match name {
            "exec" => Some(DriverSchema {
                accepts_deferred: false,
                fields: vec![
                    field("cmd", ParamType::String, "Command line to run.", true),
                    field(
                        "env",
                        ParamType::map(ParamType::String),
                        "Environment variables.",
                        false,
                    ),
                    field(
                        "workdir",
                        ParamType::one_of(["caller", "tree_root", "tree_package"]),
                        "Where the program runs.",
                        false,
                    ),
                ],
            }),
            "go_binary" => Some(DriverSchema {
                accepts_deferred: false,
                fields: vec![
                    field("pkg", ParamType::String, "Go package to build.", true),
                    field(
                        "ldflags",
                        ParamType::list(ParamType::String),
                        "Linker flags.",
                        false,
                    ),
                ],
            }),
            _ => None,
        }
    }
    fn driver_names(&self) -> Vec<String> {
        self.wait_for_gate();
        vec!["exec".to_string(), "go_binary".to_string()]
    }
    fn provider_names(&self) -> Vec<String> {
        vec!["go".to_string()]
    }
    fn provider_state_schema(&self, name: &str) -> Option<StateSchema> {
        (name == "go").then(|| StateSchema {
            fields: vec![
                StateField {
                    name: "go_codegen_root".to_string(),
                    ty: ParamType::Bool,
                    doc: "Mark this package as a Go codegen root.".to_string(),
                    required: false,
                },
                // A `bool | "…" | …` union whose literals include ones that
                // cannot be offered: the empty string, and two that cannot
                // sit verbatim between quotes.
                StateField {
                    name: "buildmode".to_string(),
                    ty: ParamType::union(vec![
                        ParamType::Bool,
                        ParamType::one_of(["", "default", "pie", "say\"hi", "tab\tbed"]),
                    ]),
                    doc: "How the package is built.".to_string(),
                    required: false,
                },
            ],
        })
    }
    fn provider_options(&self, name: &str) -> hplugin::config::Options {
        if name == "buildfile" {
            self.buildfile.clone()
        } else {
            hplugin::config::Options::default()
        }
    }
    fn list_packages(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.listed.package_calls.fetch_add(1, Ordering::SeqCst);
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let walked = futures::executor::block_on(self.buildfile_provider().list_packages(
            hplugin::provider::ListPackagesRequest {
                prefix: hmodel::htpkg::PkgBuf::from(prefix),
            },
            &ctoken,
        ))?;
        let mut packages: Vec<String> = walked
            .filter_map(Result::ok)
            .map(|r| r.pkg.to_string())
            .chain(self.listed.extra_packages())
            .filter(|p| p.starts_with(prefix))
            .collect();
        packages.sort_unstable();
        packages.dedup();
        Ok(packages)
    }
    fn list_targets(&self, package: &str) -> anyhow::Result<Vec<String>> {
        self.listed.target_calls.fetch_add(1, Ordering::SeqCst);
        if self.listed.fails(package) {
            anyhow::bail!("provider `go` failed to list //{package}");
        }
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let listed = futures::executor::block_on(self.buildfile_provider().list(
            hplugin::provider::ListRequest {
                request_id: "lsp-test".to_string(),
                package: hmodel::htpkg::PkgBuf::from(package),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ctoken,
        ));
        // A package with no BUILD file is not the buildfile provider's.
        let mut names: Vec<String> = listed
            .map(|it| {
                it.filter_map(Result::ok)
                    .map(|r| r.addr.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        names.extend(self.listed.extra_targets(package));
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }
    fn list_targets_meta(&self, package: &str) -> anyhow::Result<Vec<ListedTarget>> {
        let metas = self
            .attached
            .metas
            .lock()
            .expect("attached lock")
            .get(package)
            .cloned()
            .unwrap_or_default();
        Ok(self
            .list_targets(package)?
            .into_iter()
            .map(|name| ListedTarget {
                meta: metas.get(&name).cloned(),
                name,
            })
            .collect())
    }
    /// The canned rows of the query's file, as the engine's resolver would
    /// answer them for `heph inspect file --json`: every row through
    /// [`row_json`], the one rendering the lens arguments share.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "`Fail::Panic` stands in for a resolver that panics"
    )]
    fn file_targets(&self, query: FileTargetsQuery) -> Result<FileTargetsAnswer, FileTargetsError> {
        self.attached
            .queries
            .lock()
            .expect("attached lock")
            .push(query.clone());
        let gate = self.attached.gate.lock().expect("attached lock").clone();
        if let Some(gate) = gate {
            gate.wait();
        }
        let fail = *self.attached.fail.lock().expect("attached lock");
        match fail {
            Some(Fail::Panic) => panic!("the resolver panicked (on purpose)"),
            Some(Fail::Refused) => {
                return Err(FileTargetsError::Refused(format!(
                    "`{}` is a directory, not a file",
                    query.file
                )));
            }
            Some(Fail::Failed) => {
                return Err(FileTargetsError::Failed(anyhow::anyhow!(
                    "provider `go` failed to list //{}",
                    query.file
                )));
            }
            None => {}
        }
        let rows: Vec<Row> = self
            .attached
            .rows
            .lock()
            .expect("attached lock")
            .get(&query.file)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| query.line.is_none_or(|l| r.at.holds(l)))
            .collect();
        let json = json!({
            "file": query.file,
            "line": query.line,
            "rows": rows.iter().map(|r| row_json(r).expect("row json")).collect::<Vec<_>>(),
            "skipped": [],
            "with_entries": !rows.is_empty(),
            "explain": query.explain.then(|| json!({"owners": [], "targets": [], "patterns": []})),
        });
        Ok(FileTargetsAnswer { rows, json })
    }
    fn invalidate_changed(&self, rel: &str) {
        self.attached
            .invalidated
            .lock()
            .expect("attached lock")
            .push(rel.to_string());
    }
    fn invalidate_all_packages(&self) {
        self.attached
            .invalidated_all
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn local_plugin_paths(&self) -> Vec<PathBuf> {
        self.plugin_paths.clone()
    }
}

// ---------------------------------------------------------------------------
// The harness.
// ---------------------------------------------------------------------------

/// An open document and the cursor position its fixture marked.
#[derive(Clone, Debug)]
struct Doc {
    uri: String,
    text: String,
    line: u32,
    character: u32,
    version: i32,
}

impl Doc {
    fn position(&self) -> Value {
        json!({"line": self.line, "character": self.character})
    }
}

/// Strip the `│` marker and return the text plus its 0-based (line, column),
/// the column counted in the named position encoding. Lines end at `\n`,
/// `\r\n` or a lone `\r`, as the LSP defines them. Without a marker the
/// cursor is at the end of the text.
fn split_cursor_in(fixture: &str, encoding: &str) -> (String, u32, u32) {
    let (before, after) = match fixture.split_once(CURSOR) {
        Some((b, a)) => (b, a),
        None => (fixture, ""),
    };
    let mut line = 0u32;
    let mut line_start = 0usize;
    let bytes = before.as_bytes();
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'\n' || (b == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
            line += 1;
            line_start = i + 1;
        }
        i += 1;
    }
    let tail = before.get(line_start..).unwrap_or("");
    let character = match encoding {
        "utf-8" => tail.len(),
        "utf-32" => tail.chars().count(),
        _ => tail.encode_utf16().count(),
    } as u32;
    (format!("{before}{after}"), line, character)
}

/// The byte offset of a UTF-16 LSP position in `text`.
fn byte_of(text: &str, pos: &Value) -> usize {
    let line = pos["line"].as_u64().expect("line") as usize;
    let character = pos["character"].as_u64().expect("character") as usize;
    let mut starts = vec![0usize];
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'\n' {
            starts.push(i + 1);
        } else if b == b'\r' {
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            starts.push(i + 1);
        }
        i += 1;
    }
    let start = starts[line];
    let mut units = 0;
    for (off, c) in text[start..].char_indices() {
        if units >= character {
            return start + off;
        }
        units += c.len_utf16();
    }
    text.len()
}

/// `text` with a completion item's text edit applied.
fn apply(text: &str, item: &Value) -> String {
    let edit = &item["textEdit"];
    let start = byte_of(text, &edit["range"]["start"]);
    let end = byte_of(text, &edit["range"]["end"]);
    format!(
        "{}{}{}",
        &text[..start],
        edit["newText"].as_str().expect("newText"),
        &text[end..]
    )
}

/// A file URI for an absolute path, percent-encoding what a URI may not carry.
fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

struct Lsp {
    client: Connection,
    server: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    rt: Option<tokio::runtime::Runtime>,
    dir: tempfile::TempDir,
    gate: Option<Arc<Gate>>,
    next_id: i32,
    /// Every `publishDiagnostics` params object received, in order.
    diagnostics: Vec<Value>,
    /// Every `window/showMessage` params object received, in order.
    messages: Vec<Value>,
    /// Every `$/progress` params object received, in order.
    progress: Vec<Value>,
    /// Every request the server sent the client, in order.
    server_requests: Vec<Request>,
    /// The fake engine's listing.
    listed: Arc<Listed>,
    /// The fake engine's attached targets and metas.
    attached: Arc<Attached>,
    /// The position encoding the server chose at `initialize`.
    encoding: String,
}

impl Lsp {
    /// A server over an empty workspace, not yet initialized.
    fn new() -> Lsp {
        Lsp::with(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
        )
    }

    /// A server whose registry snapshot waits on the returned gate, and whose
    /// `initialize` does not wait for it.
    fn new_gated() -> (Lsp, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        let lsp = Lsp::with(
            Some(Arc::clone(&gate)),
            plugin_buildfile::pluginbuildfile::LspRunOptions {
                registry_wait: Duration::ZERO,
                ..plugin_buildfile::pluginbuildfile::LspRunOptions::default()
            },
        );
        (lsp, gate)
    }

    /// A server whose listings live an hour, so a test that counts the
    /// engine's listings never races the TTL; not yet initialized.
    fn new_cached() -> Lsp {
        Lsp::with(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions {
                listing_ttl: Duration::from_secs(3600),
                ..plugin_buildfile::pluginbuildfile::LspRunOptions::default()
            },
        )
    }

    fn with(
        gate: Option<Arc<Gate>>,
        options: plugin_buildfile::pluginbuildfile::LspRunOptions,
    ) -> Lsp {
        Lsp::with_buildfile(gate, options, hplugin::config::Options::default())
    }

    /// [`Lsp::with`], the workspace's buildfile options set to `buildfile`.
    fn with_buildfile(
        gate: Option<Arc<Gate>>,
        options: plugin_buildfile::pluginbuildfile::LspRunOptions,
        buildfile: hplugin::config::Options,
    ) -> Lsp {
        Lsp::with_registry(gate, options, buildfile, |_| registry())
    }

    /// [`Lsp::with_buildfile`], the engine's function registry built by
    /// `registry` over the workspace root.
    fn with_registry(
        gate: Option<Arc<Gate>>,
        options: plugin_buildfile::pluginbuildfile::LspRunOptions,
        buildfile: hplugin::config::Options,
        registry: impl FnOnce(&Path) -> Arc<FunctionRegistry>,
    ) -> Lsp {
        let dir = tempfile::tempdir().expect("tempdir");
        // Canonical, so macOS `/var` vs `/private/var` never splits a path.
        let root = dir.path().canonicalize().expect("canonical root");
        let registry = registry(&root);
        let listed = Arc::new(Listed::default());
        let attached = Arc::new(Attached::default());
        let engine: Arc<dyn LspEngine> = Arc::new(FakeEngine {
            root,
            registry,
            gate: gate.clone(),
            buildfile,
            listed: Arc::clone(&listed),
            attached: Arc::clone(&attached),
            plugin_paths: Vec::new(),
        });
        Lsp::serve(dir, gate, engine, options, listed, attached)
    }

    /// [`Lsp::with_node_plugin`], served by an engine that names the `node`
    /// plugin's directory as a local plugin path, and a server that
    /// rebuilds it: each build parses the plugin as it is on disk then, and
    /// fails when it does not parse. Also returns how many engines were
    /// built.
    fn with_rebuilt_node_plugin() -> (Lsp, Arc<std::sync::atomic::AtomicUsize>) {
        Lsp::with_node_files(&[])
    }

    /// [`Lsp::with_rebuilt_node_plugin`], `files` written over the plugin's
    /// before the server starts. While [`NODE_MANIFEST`] is there and says
    /// `bad`, a build fails as the engine's does for a plugin it cannot load.
    fn with_node_files(files: &[(&str, &str)]) -> (Lsp, Arc<std::sync::atomic::AtomicUsize>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let _first = registry_with_node(&root);
        for (rel, text) in files {
            std::fs::write(root.join(rel), text).expect("write file");
        }
        let listed = Arc::new(Listed::default());
        let attached = Arc::new(Attached::default());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let engines = plugin_buildfile::pluginbuildfile::LspEngineFactory::new(root.clone(), {
            let (listed, attached, builds) = (
                Arc::clone(&listed),
                Arc::clone(&attached),
                Arc::clone(&builds),
            );
            move || {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let bad =
                    std::fs::read_to_string(root.join(NODE_MANIFEST)).is_ok_and(|m| m == "bad");
                let registry = if bad {
                    Err(anyhow::anyhow!("plugin \"node\": asset \"src\" is missing"))
                } else {
                    node_registry(&root)
                };
                let registry = registry.map_err(|e| {
                    let failed = hplugin::load_error::PluginsNotLoaded {
                        entries: vec![hplugin::load_error::NotLoadedEntry {
                            entry: hconfig::PluginIdentifier::Path(format!("./{NODE_MANIFEST}")),
                            message: format!("{e:#}"),
                            in_a_file: !bad,
                        }],
                        local_paths: vec![root.join(NODE_PLUGIN_DIR)],
                    };
                    failed.mark(e)
                })?;
                Ok(Arc::new(FakeEngine {
                    root: root.clone(),
                    registry,
                    gate: None,
                    buildfile: hplugin::config::Options::default(),
                    listed: Arc::clone(&listed),
                    attached: Arc::clone(&attached),
                    plugin_paths: vec![root.join(NODE_PLUGIN_DIR)],
                }) as Arc<dyn LspEngine>)
            }
        });
        let mut lsp = Lsp::serve_with(dir, None, listed, attached, move |connection| {
            plugin_buildfile::pluginbuildfile::lsp_run(
                connection,
                engines,
                plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
            )
        });
        lsp.initialize();
        (lsp, builds)
    }

    /// Serve `engine` over the workspace `dir` on a server thread.
    fn serve(
        dir: tempfile::TempDir,
        gate: Option<Arc<Gate>>,
        engine: Arc<dyn LspEngine>,
        options: plugin_buildfile::pluginbuildfile::LspRunOptions,
        listed: Arc<Listed>,
        attached: Arc<Attached>,
    ) -> Lsp {
        Lsp::serve_with(dir, gate, listed, attached, move |connection| {
            plugin_buildfile::pluginbuildfile::lsp_run_with(connection, engine, options)
        })
    }

    /// Run `server` over the workspace `dir` on a server thread.
    fn serve_with(
        dir: tempfile::TempDir,
        gate: Option<Arc<Gate>>,
        listed: Arc<Listed>,
        attached: Arc<Attached>,
        server: impl FnOnce(Connection) -> anyhow::Result<()> + Send + 'static,
    ) -> Lsp {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (client, server_end) = Connection::memory();
        let handle = rt.handle().clone();
        let server = std::thread::spawn(move || {
            let _guard = handle.enter();
            server(server_end)
        });
        Lsp {
            client,
            server: Some(server),
            rt: Some(rt),
            dir,
            gate,
            next_id: 0,
            diagnostics: Vec::new(),
            messages: Vec::new(),
            progress: Vec::new(),
            server_requests: Vec::new(),
            listed,
            attached,
            encoding: "utf-16".to_string(),
        }
    }

    /// A server whose `textDocument/codeLens` waits `lens_wait` for its rows;
    /// not yet initialized.
    fn with_lens_wait(lens_wait: Duration) -> Lsp {
        Lsp::with(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions {
                lens_wait,
                ..plugin_buildfile::pluginbuildfile::LspRunOptions::default()
            },
        )
    }

    /// [`Lsp::start`], the registry holding the Starlark plugin `node` too
    /// ([`registry_with_node`]).
    fn with_node_plugin() -> Lsp {
        let mut lsp = Lsp::with_registry(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
            hplugin::config::Options::default(),
            registry_with_node,
        );
        lsp.initialize();
        lsp
    }

    /// A server, initialized with default client capabilities.
    fn start() -> Lsp {
        let mut lsp = Lsp::new();
        lsp.initialize();
        lsp
    }

    /// [`Lsp::start`] over the standard workspace: `lib/BUILD` declares
    /// target `util` on line 1, `x/y.star` defines `foo` and `fun`.
    fn workspace() -> Lsp {
        let lsp = Lsp::start();
        lsp.write(
            "lib/BUILD",
            "# lib\ntarget(name = \"util\", driver = \"exec\", cmd = \"true\")\n",
        );
        lsp.write("x/y.star", "def foo():\n    pass\n\ndef fun():\n    pass\n");
        lsp
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().expect("canonical root")
    }

    /// Write a file into the workspace (on disk, not opened).
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&path, text).expect("write fixture");
        path
    }

    fn uri(&self, rel: &str) -> String {
        file_uri(&self.root().join(rel))
    }

    fn send(&self, msg: Message) {
        self.client.sender.send(msg).expect("server hung up");
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(Message::Notification(Notification {
            method: method.to_string(),
            params,
        }));
    }

    /// Send a request and wait for its response, collecting notifications.
    fn request_raw(&mut self, method: &str, params: Value) -> lsp_server::Response {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        self.send(Message::Request(Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        }));
        self.wait_response(&id)
    }

    fn wait_response(&mut self, id: &RequestId) -> lsp_server::Response {
        loop {
            let msg = self
                .client
                .receiver
                .recv_timeout(TIMEOUT)
                .expect("no response within the timeout: the server hangs");
            match msg {
                Message::Response(resp) if &resp.id == id => return resp,
                other => self.collect(other),
            }
        }
    }

    /// Keep a message that answers no request of the client's.
    fn collect(&mut self, msg: Message) {
        match msg {
            Message::Response(_) => {}
            Message::Request(req) => self.server_requests.push(req),
            Message::Notification(n) => match n.method.as_str() {
                "textDocument/publishDiagnostics" => self.diagnostics.push(n.params),
                "window/showMessage" => self.messages.push(n.params),
                "$/progress" => self.progress.push(n.params),
                _ => {}
            },
        }
    }

    /// Take the first request the server sent with `method`, waiting
    /// (bounded) for one when none has arrived yet.
    fn next_server_request(&mut self, method: &str) -> Request {
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            if let Some(i) = self.server_requests.iter().position(|r| r.method == method) {
                return self.server_requests.remove(i);
            }
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                panic!("no `{method}` request within {TIMEOUT:?}");
            };
            match self.client.receiver.recv_timeout(left) {
                Ok(msg) => self.collect(msg),
                Err(e) => panic!("no `{method}` request: {e}"),
            }
        }
    }

    /// The requests with `method` the server sent so far, collected.
    fn server_requests_of(&self, method: &str) -> usize {
        self.server_requests
            .iter()
            .filter(|r| r.method == method)
            .count()
    }

    /// Send a request and return its `result`, failing on an error response.
    fn request(&mut self, method: &str, params: Value) -> Value {
        match self.request_raw(method, params).response_result {
            Ok(result) => result,
            Err(e) => panic!("{method} answered with an error: {e:?}"),
        }
    }

    fn initialize_with(&mut self, capabilities: Value) -> Value {
        self.initialize_with_options(capabilities, Value::Null)
    }

    /// [`Lsp::initialize_with`], sending `options` as the
    /// `initializationOptions`.
    fn initialize_with_options(&mut self, capabilities: Value, options: Value) -> Value {
        let root = self.root();
        let result = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": file_uri(&root),
                "workspaceFolders": [{"uri": file_uri(&root), "name": "ws"}],
                "capabilities": capabilities,
                "initializationOptions": options,
            }),
        );
        self.notify("initialized", json!({}));
        if let Some(enc) = result
            .pointer("/capabilities/positionEncoding")
            .and_then(Value::as_str)
        {
            self.encoding = enc.to_string();
        }
        result
    }

    fn initialize(&mut self) -> Value {
        self.initialize_with(json!({}))
    }

    /// Send `shutdown` then `exit`, and return what the server loop returned.
    fn shutdown_and_exit(&mut self) -> anyhow::Result<()> {
        let resp = self.request_raw("shutdown", Value::Null);
        if let Err(e) = resp.response_result {
            anyhow::bail!("shutdown answered with an error: {e:?}");
        }
        self.notify("exit", Value::Null);
        self.join()
    }

    /// Wait (bounded) for the server loop to return.
    fn join(&mut self) -> anyhow::Result<()> {
        let Some(server) = self.server.take() else {
            anyhow::bail!("the server was already joined");
        };
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !server.is_finished() {
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("the server loop did not return within {TIMEOUT:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        server
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the server thread panicked")))
    }

    /// The error code of a request's response, if it failed.
    fn error_code(&mut self, method: &str, params: Value) -> Option<i32> {
        self.request_raw(method, params)
            .response_result
            .err()
            .map(|e| e.code)
    }

    /// Open `rel` with the fixture's text (cursor marker stripped). The file
    /// is also written to disk so load resolution sees it.
    fn open(&mut self, rel: &str, fixture: &str) -> Doc {
        let (text, line, character) = split_cursor_in(fixture, &self.encoding);
        self.write(rel, &text);
        let uri = self.uri(rel);
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": "starlark", "version": 1, "text": text,
            }}),
        );
        Doc {
            uri,
            text,
            line,
            character,
            version: 1,
        }
    }

    /// Replace the whole text of an open document (full sync), returning the
    /// new cursor.
    fn change(&mut self, doc: &Doc, fixture: &str) -> Doc {
        let (text, line, character) = split_cursor_in(fixture, &self.encoding);
        let version = doc.version + 1;
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": doc.uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        );
        Doc {
            uri: doc.uri.clone(),
            text,
            line,
            character,
            version,
        }
    }

    fn close(&mut self, doc: &Doc) {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": doc.uri}}),
        );
    }

    /// Round-trip one request, so every notification the server sent before
    /// handling it has been collected.
    fn barrier(&mut self) {
        let uri = self.uri("__barrier__/BUILD");
        self.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
        );
    }

    /// The diagnostics most recently published for `doc`.
    fn last_diagnostics(&self, doc: &Doc) -> Option<Vec<Value>> {
        self.diagnostics
            .iter()
            .rev()
            .find(|d| d["uri"] == json!(doc.uri))
            .map(|d| d["diagnostics"].as_array().cloned().unwrap_or_default())
    }

    fn at(&self, doc: &Doc) -> Value {
        json!({"textDocument": {"uri": doc.uri}, "position": doc.position()})
    }

    fn completion(&mut self, doc: &Doc) -> Value {
        let params = self.at(doc);
        self.request("textDocument/completion", params)
    }

    /// Completion as an editor sends it when `trigger` was just typed.
    fn completion_triggered(&mut self, doc: &Doc, trigger: &str) -> Value {
        let mut params = self.at(doc);
        params["context"] = json!({"triggerKind": 2, "triggerCharacter": trigger});
        self.request("textDocument/completion", params)
    }

    fn hover(&mut self, doc: &Doc) -> Value {
        let params = self.at(doc);
        self.request("textDocument/hover", params)
    }

    fn definition(&mut self, doc: &Doc) -> Value {
        let params = self.at(doc);
        self.request("textDocument/definition", params)
    }

    /// Signature help as an editor sends it when `trigger` was just typed.
    fn signature_help(&mut self, doc: &Doc, trigger: &str) -> Value {
        let mut params = self.at(doc);
        params["context"] =
            json!({"triggerKind": 2, "triggerCharacter": trigger, "isRetrigger": false});
        self.request("textDocument/signatureHelp", params)
    }

    fn document_symbols(&mut self, uri: &str) -> Value {
        self.request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri}}),
        )
    }

    /// The resolver's classification of the cursor (test support).
    fn explain(&mut self, doc: &Doc) -> Value {
        let params = self.at(doc);
        self.request("heph/explain", params)
    }
}

impl Drop for Lsp {
    fn drop(&mut self) {
        if let Some(gate) = &self.gate {
            gate.release();
        }
        let attached_gate = self.attached.gate.lock().ok().and_then(|g| g.clone());
        if let Some(gate) = attached_gate {
            gate.release();
        }
        // Best effort: ask the server to shut down, then hang up. Neither may
        // block a failing test, so nothing here waits on the server.
        self.next_id += 1;
        let _sent = self.client.sender.send(Message::Request(Request {
            id: RequestId::from(self.next_id),
            method: "shutdown".to_string(),
            params: Value::Null,
        }));
        let _sent = self.client.sender.send(Message::Notification(Notification {
            method: "exit".to_string(),
            params: Value::Null,
        }));
        drop(self.server.take());
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

// ---------------------------------------------------------------------------
// Response readers.
// ---------------------------------------------------------------------------

/// The completion items of a response, whichever shape it came in.
fn items(result: &Value) -> Vec<Value> {
    match result {
        Value::Array(items) => items.clone(),
        Value::Object(list) => list
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn labels(result: &Value) -> Vec<String> {
    items(result)
        .iter()
        .filter_map(|i| i.get("label").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn has(result: &Value, label: &str) -> bool {
    labels(result).iter().any(|l| l == label)
}

fn item(result: &Value, label: &str) -> Value {
    items(result)
        .into_iter()
        .find(|i| i["label"] == label)
        .unwrap_or_else(|| panic!("no `{label}` item in {result}"))
}

/// Whether an item follows heph's conventions (sortText `0_<label>`).
fn is_heph(item: &Value) -> bool {
    item["sortText"].as_str() == item["label"].as_str().map(|l| format!("0_{l}")).as_deref()
}

fn heph_items(result: &Value) -> Vec<Value> {
    items(result).into_iter().filter(is_heph).collect()
}

/// The hover's text, whichever shape it came in.
fn hover_text(result: &Value) -> String {
    let Some(contents) = result.get("contents") else {
        return String::new();
    };
    let one = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => o
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    };
    match contents {
        Value::Array(parts) => parts.iter().map(one).collect::<Vec<_>>().join("\n\n"),
        other => one(other),
    }
}

/// `(uri, line)` of every location in a definition response.
fn targets(result: &Value) -> Vec<(String, u64)> {
    let all = match result {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![result.clone()],
        _ => Vec::new(),
    };
    all.iter()
        .filter_map(|l| {
            let uri = l
                .get("targetUri")
                .or_else(|| l.get("uri"))?
                .as_str()?
                .to_string();
            let range = l.get("targetSelectionRange").or_else(|| l.get("range"))?;
            Some((uri, range.get("start")?.get("line")?.as_u64()?))
        })
        .collect()
}

/// The four fields of a resolution's site every broken variant must keep:
/// kind, enclosing call, keyword and string prefix.
fn fields(explained: &Value) -> (Value, Value, Value, Value) {
    let site = &explained["site"];
    (
        site["kind"].clone(),
        site["call"].clone(),
        site["keyword"].clone(),
        site["prefix"].clone(),
    )
}

fn kind(explained: &Value) -> String {
    explained["site"]["kind"].as_str().unwrap_or("").to_string()
}

fn reason(explained: &Value) -> Option<String> {
    explained["reason"]["reason"].as_str().map(str::to_string)
}

fn degraded(explained: &Value) -> Vec<String> {
    explained["degraded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["degraded"].as_str().map(str::to_string))
        .collect()
}

fn degraded_entry(explained: &Value, name: &str) -> Value {
    explained["degraded"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["degraded"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no `{name}` in {explained}"))
}

/// The base `target(` keys.
const TARGET_KEYS: [&str; 9] = [
    "approval",
    "attach",
    "doc",
    "driver",
    "endpoints",
    "labels",
    "name",
    "params",
    "transitive",
];

/// The keys left in `target(name = "x", driver = "exec", │)`: `target`'s own
/// and the `exec` driver's.
const EXEC_MISSING_KEYS: [&str; 10] = [
    "approval",
    "attach",
    "cmd",
    "doc",
    "endpoints",
    "env",
    "labels",
    "params",
    "transitive",
    "workdir",
];

// ---------------------------------------------------------------------------
// Per site kind.
// ---------------------------------------------------------------------------

#[test]
fn hover_on_target_callee_shows_schema_for_selected_driver() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "tar│get(name = \"x\", driver = \"exec\", cmd = \"true\")\n",
    );
    let text = hover_text(&lsp.hover(&doc));
    assert!(text.contains("cmd"), "narrowed to exec's fields: {text}");
    assert!(!text.contains("ldflags"), "not go_binary's: {text}");

    let doc = lsp.open(
        "go/BUILD",
        "tar│get(name = \"x\", driver = \"go_binary\")\n",
    );
    let text = hover_text(&lsp.hover(&doc));
    assert!(text.contains("ldflags") && !text.contains("cmd"), "{text}");

    // A file that rebinds `target` gets no heph schema.
    let doc = lsp.open(
        "rebound/BUILD",
        "def target(**kw):\n    pass\n\ntar│get(name = \"x\", driver = \"exec\")\n",
    );
    let text = hover_text(&lsp.hover(&doc));
    assert!(!text.contains("cmd"), "rebound: no schema: {text}");
}

/// The stock hover renders an undocumented global as its name in a level-one
/// heading, and answers anywhere on a dotted chain with its root's hover. A
/// hover that is only a heading says nothing, so none is sent.
#[test]
fn hover_that_is_only_a_heading_is_dropped() {
    let mut lsp = Lsp::start();
    for (path, src) in [
        (
            "root/BUILD",
            "x = he│ph.fs.join(\"a\", \"b\").removesuffix(\".proto\")\n",
        ),
        (
            "method/BUILD",
            "x = heph.fs.join(\"a\", \"b\").removesu│ffix(\".proto\")\n",
        ),
    ] {
        let doc = lsp.open(path, src);
        let result = lsp.hover(&doc);
        assert!(result.is_null(), "{path}: {}", hover_text(&result));
    }

    // A documented local `def` still gets the stock hover, heading and all.
    let doc = lsp.open(
        "def/BUILD",
        "def f():\n    \"\"\"Makes things.\"\"\"\n    pass\n\nf│()\n",
    );
    let text = hover_text(&lsp.hover(&doc));
    assert!(text.contains("Makes things."), "{text}");
}

#[test]
fn completion_in_driver_value_lists_drivers_in_both_quote_styles() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"│\")\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec", "go_binary"]);

    let doc = lsp.open("single/BUILD", "target(name = 'x', driver = '│')\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec", "go_binary"]);

    // Replace policy: no stock items beside them.
    let doc = lsp.open("prefix/BUILD", "target(name = \"x\", driver = \"ex│\")\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec"]);

    // Nothing outside a `target(` call.
    let doc = lsp.open("outside/BUILD", "driver = \"│\"\n");
    let result = lsp.completion(&doc);
    assert!(heph_items(&result).is_empty(), "{result}");
}

#[test]
fn completion_in_provider_value_lists_providers() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "provider_state(provider = \"│\")\n");
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), vec!["go"]);
    assert_eq!(
        item(&result, "go")["kind"],
        json!(20),
        "ENUM_MEMBER, like drivers"
    );
    let doc = lsp.open("single/BUILD", "provider_state(provider = '│')\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["go"]);
}

#[test]
fn completion_in_target_call_offers_only_missing_keys() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"exec\", │)\n");
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        EXEC_MISSING_KEYS,
        "only the missing heph keys"
    );

    // A non-driver value position: stock locals pass through, no keys.
    let doc = lsp.open(
        "value/BUILD",
        "MY_CMD = \"x\"\ntarget(name = \"x\", driver = \"exec\", cmd = M│)\n",
    );
    let result = lsp.completion(&doc);
    assert!(has(&result, "MY_CMD"), "the local passes through: {result}");
    assert!(heph_items(&result).is_empty(), "no schema keys: {result}");
}

#[test]
fn completion_in_unclosed_target_call_still_resolves() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"exec\", │");
    let result = lsp.completion(&doc);
    assert!(has(&result, "cmd") && !has(&result, "name"), "{result}");

    // Reached by an edit from a parsing document, so a stale AST exists.
    let doc = lsp.open("edited/BUILD", "target(name = \"x\", driver = \"exec\")\n");
    let doc = lsp.change(&doc, "target(name = \"x\", driver = \"exec\", │");
    let result = lsp.completion(&doc);
    assert!(has(&result, "cmd") && !has(&result, "name"), "{result}");
}

// ---------------------------------------------------------------------------
// Keyword arguments of a call to a loaded, local or global function.
// ---------------------------------------------------------------------------

/// A loaded rule with positional, defaulted, variadic and keyword-only
/// parameters.
const RULE_DEFS: &str =
    "def my_rule(name, srcs_glob, out_dir = None, *args, visibility_x = [], **kwargs):\n    pass\n";
const RULE_LOAD: &str = "load(\"//x:defs.star\", \"my_rule\")\n\nZZ_LOCAL = 1\n";

/// The labels of the items ranked before everything else, in response order,
/// and whether every other item ranks after them.
fn ranked_first(result: &Value) -> Vec<String> {
    let all = items(result);
    let first: Vec<String> = all
        .iter()
        .take_while(|i| is_heph(i))
        .filter_map(|i| i["label"].as_str().map(str::to_string))
        .collect();
    let rest = all.get(first.len()..).unwrap_or_default();
    for other in rest {
        let sort = other["sortText"]
            .as_str()
            .or(other["label"].as_str())
            .unwrap_or_default();
        for f in &first {
            assert!(
                format!("0_{f}").as_str() < sort,
                "`{sort}` must rank after the parameters: {result}"
            );
        }
    }
    first
}

#[test]
fn completion_in_loaded_function_call_ranks_its_parameters_first() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    let doc = lsp.open("BUILD", &format!("{RULE_LOAD}my_rule(│)\n"));
    assert_eq!(kind(&lsp.explain(&doc)), "arg_key");
    let result = lsp.completion(&doc);
    assert_eq!(
        ranked_first(&result),
        vec!["name", "out_dir", "srcs_glob", "visibility_x"],
        "the keyword-usable parameters, first: {result}"
    );
    assert!(!has(&result, "args") && !has(&result, "kwargs"), "{result}");
    assert!(has(&result, "ZZ_LOCAL"), "the stock items follow: {result}");
    // Shaped like heph's target keys: a field inserting `name = `.
    let srcs = item(&result, "srcs_glob");
    assert_eq!(srcs["kind"], json!(5), "FIELD: {srcs}");
    assert_eq!(srcs["filterText"], json!("srcs_glob"));
    assert_eq!(
        apply(&doc.text, &srcs),
        format!("{RULE_LOAD}my_rule(srcs_glob = )\n")
    );
}

#[test]
fn completion_in_loaded_function_call_drops_written_keywords() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    let doc = lsp.open(
        "BUILD",
        &format!("{RULE_LOAD}my_rule(name = \"a\", out_dir = \"o\", │)\n"),
    );
    let result = lsp.completion(&doc);
    assert_eq!(ranked_first(&result), vec!["srcs_glob", "visibility_x"]);
    assert!(
        !has(&result, "name") && !has(&result, "out_dir"),
        "a written keyword is never offered again: {result}"
    );
}

#[test]
fn completion_in_unclosed_loaded_function_call_mid_word() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    let doc = lsp.open("BUILD", &format!("{RULE_LOAD}my_rule(name = \"a\", sr│"));
    let result = lsp.completion(&doc);
    assert_eq!(ranked_first(&result), vec!["srcs_glob"], "{result}");
    let srcs = item(&result, "srcs_glob");
    assert_eq!(
        apply(&doc.text, &srcs),
        format!("{RULE_LOAD}my_rule(name = \"a\", srcs_glob = "),
        "the typed word is replaced"
    );

    // Reached by an edit from a parsing document, so a stale AST exists.
    let base = lsp.open(
        "edited/BUILD",
        &format!("{RULE_LOAD}my_rule(name = \"a\")\n"),
    );
    let doc = lsp.change(&base, &format!("{RULE_LOAD}my_rule(name = \"a\", sr│"));
    assert_eq!(ranked_first(&lsp.completion(&doc)), vec!["srcs_glob"]);
}

#[test]
fn completion_in_loaded_function_call_with_an_error_after_the_cursor() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    let doc = lsp.open(
        "BUILD",
        &format!("{RULE_LOAD}my_rule(out│)\n\nbroken = (\n"),
    );
    assert_eq!(ranked_first(&lsp.completion(&doc)), vec!["out_dir"]);
}

#[test]
fn completion_in_local_def_call_ranks_its_parameters_first() {
    let mut lsp = Lsp::start();
    let src =
        "def helper(alpha, beta = 1, *, gamma):\n    pass\n\nZZ_LOCAL = 1\nhelper(alpha = 1, │)\n";
    let doc = lsp.open("BUILD", src);
    let result = lsp.completion(&doc);
    assert_eq!(ranked_first(&result), vec!["beta", "gamma"], "{result}");
    assert!(!has(&result, "alpha"), "{result}");
    assert!(has(&result, "ZZ_LOCAL"), "{result}");

    // Unclosed and mid-word: the `def` is read from the tokens.
    let doc = lsp.open(
        "broken/BUILD",
        "def helper(alpha, beta = 1):\n    pass\n\nhelper(be│",
    );
    assert_eq!(ranked_first(&lsp.completion(&doc)), vec!["beta"]);
}

#[test]
fn completion_in_global_builtin_call_ranks_its_keywords_first() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = glob(\"*.go\", │)\n");
    let first = ranked_first(&lsp.completion(&doc));
    assert!(first.contains(&"abs".to_string()), "{first:?}");
    assert!(first.contains(&"exclude".to_string()), "{first:?}");
}

#[test]
fn completion_in_call_to_a_near_miss_name_offers_no_parameters() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    for (i, call) in ["my_rul(│)\n", "my_rule_x(│)\n", "x.my_rule(│)\n"]
        .iter()
        .enumerate()
    {
        let doc = lsp.open(&format!("n{i}/BUILD"), &format!("{RULE_LOAD}{call}"));
        let result = lsp.completion(&doc);
        assert!(heph_items(&result).is_empty(), "{call:?}: {result}");
        assert!(!has(&result, "srcs_glob"), "{call:?}: {result}");
    }
}

#[test]
fn completion_in_target_call_is_unaffected_by_loaded_functions() {
    let mut lsp = Lsp::start();
    lsp.write("x/defs.star", RULE_DEFS);
    let doc = lsp.open(
        "BUILD",
        &format!("{RULE_LOAD}target(name = \"x\", driver = \"exec\", │)\n"),
    );
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        EXEC_MISSING_KEYS,
        "only the missing heph keys"
    );
    assert_eq!(kind(&lsp.explain(&doc)), "target_key");
    // A value position of a loaded call is still the stock answer.
    let doc = lsp.open("value/BUILD", &format!("{RULE_LOAD}my_rule(name = ZZ│)\n"));
    let result = lsp.completion(&doc);
    assert!(has(&result, "ZZ_LOCAL"), "{result}");
    assert!(heph_items(&result).is_empty(), "{result}");
}

#[test]
fn completion_in_provider_state_offers_provider_then_schema() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "provider_state(│)\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["provider"]);

    let doc = lsp.open("chosen/BUILD", "provider_state(provider = \"go\", │)\n");
    assert_eq!(
        labels(&lsp.completion(&doc)),
        vec!["buildmode", "go_codegen_root"]
    );
}

#[test]
fn completion_after_heph_dot_lists_plugins_and_core() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = heph.│\n");
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        vec!["core", "fs", "types"],
        "sorted, nothing else"
    );
    for item in items(&result) {
        assert_eq!(item["kind"], json!(9), "MODULE kind: {item}");
    }
}

/// T10: `heph.core.matrix` completes under `heph.core.`, with its typed
/// signature as the detail.
#[test]
fn completion_under_heph_core_offers_matrix() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = heph.core.│\n");
    let result = lsp.completion(&doc);
    let got = labels(&result);
    for want in ["matrix", "os", "arch"] {
        assert!(got.iter().any(|l| l == want), "no {want} in {got:?}");
    }
    let detail = item(&result, "matrix")["detail"]
        .as_str()
        .expect("detail")
        .to_string();
    assert!(
        detail.contains("axes: dict[str, list]")
            && detail.contains("default: None | dict[str, typing.Any]"),
        "{detail}"
    );
}

#[test]
fn types_completion_and_hover() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "def f(deps: heph.types.│):\n    pass\n");
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        vec![
            "Deps",
            "Env",
            "Labels",
            "Number",
            "PassEnv",
            "RuntimePassEnv",
            "Tools",
            "exec",
            "go_binary"
        ],
        "every alias, then every driver namespace, nothing else"
    );
    let deps = item(&result, "Deps");
    let expansion = deps["detail"].as_str().expect("detail").to_string();
    assert!(
        expansion.contains("list[str]") && expansion.contains("None"),
        "the detail is the expansion: {deps}"
    );

    let doc = lsp.open(
        "hover/BUILD",
        "def f(deps: heph.types.De│ps = None):\n    pass\n",
    );
    let hover = lsp.hover(&doc);
    let text = hover_text(&hover);
    assert!(text.contains("heph.types.Deps"), "{text}");
    assert!(
        text.contains(&expansion),
        "hover shows the expansion: {text}"
    );
    assert_eq!(
        hover["contents"]["value"], deps["documentation"]["value"],
        "hover and completion render the same doc"
    );
}

#[test]
fn driver_kwargs_completion_and_hover() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "def f(name: str, **kwargs: heph.types.exec.│):\n    pass\n",
    );
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        vec!["Kwargs"],
        "the driver's type, nothing else"
    );
    let kwargs = item(&result, "Kwargs");

    // Mid-word, a broken document: the prefix filters, the tail is ignored.
    let doc = lsp.open("mid/BUILD", "def f(**kwargs: heph.types.ex│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec"]);

    let doc = lsp.open(
        "hover/BUILD",
        "def f(**kwargs: heph.types.exec.Kw│args):\n    pass\n",
    );
    let hover = lsp.hover(&doc);
    let text = hover_text(&hover);
    assert!(text.contains("heph.types.exec.Kwargs"), "{text}");
    for key in [
        "- `cmd`: `None | str`",
        "- `env`: `None | dict[str, str]`",
        "- `labels`: ",
        "- `transitive`: `None | dict[str, typing.Any]`",
    ] {
        assert!(text.contains(key), "{key} in {text}");
    }
    assert!(!text.contains("`driver`"), "`driver` is not a key: {text}");
    // The schema's `required` is marked; the key's type stays optional.
    let line = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(&format!("- `{key}`:")))
            .unwrap_or_else(|| panic!("{key} in {text}"))
            .to_string()
    };
    assert_eq!(
        line("cmd"),
        "- `cmd`: `None | str` (required by the driver)"
    );
    assert_eq!(line("env"), "- `env`: `None | dict[str, str]`");
    assert!(
        !line("name").contains("required"),
        "`target()`'s own required fields are not the driver's: {text}"
    );
    assert_eq!(
        hover["contents"]["value"], kwargs["documentation"]["value"],
        "hover and completion render the same doc"
    );

    let doc = lsp.open(
        "ns/BUILD",
        "def f(**kwargs: heph.types.ex│ec.Kwargs):\n    pass\n",
    );
    let text = hover_text(&lsp.hover(&doc));
    assert!(
        text.contains("heph.types.exec") && text.contains("`Kwargs`"),
        "a driver namespace lists its members: {text}"
    );
}

/// A BUILD file whose wrapper types its `**kwargs` with a driver's `Kwargs`.
const KWARGS_BUILD: &str = "def lib(name: str, **kwargs: heph.types.exec.Kwargs):\n    \
    return target(name = name, driver = \"exec\", **kwargs)\n\n\
    lib(\"a\", cmd = \"true\")\n";

#[test]
fn driver_kwargs_document_evaluates_with_no_diagnostic() {
    let mut opts = hplugin::config::Options::default();
    opts.insert(
        "requireTypeAnnotations".to_string(),
        serde_yaml::Value::Bool(true),
    );
    let mut lsp = Lsp::with_buildfile(
        None,
        plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
        opts,
    );
    lsp.initialize();
    let doc = lsp.open("tools/BUILD", KWARGS_BUILD);
    lsp.barrier();
    let diagnostics = lsp.last_diagnostics(&doc).expect("diagnostics published");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // Each answer below needs the file to evaluate: the open document's
    // symbols, the listing, and the declaring call.
    let names: Vec<String> = syms(&lsp.document_symbols(&doc.uri))
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["//tools:a"], "the call's targets");
    let doc = lsp.open("user/BUILD", "x = [\"//tools:│\"]\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["//tools:a"]);
    let doc = lsp.open("user/BUILD", "x = [\"//tools:│a\"]\n");
    let found = targets(&lsp.definition(&doc));
    assert_eq!(
        found,
        vec![(lsp.uri("tools/BUILD"), 3)],
        "the wrapper's call, not the BUILD file"
    );
}

#[test]
fn driver_kwargs_reach_evaluation_when_the_registry_lands_late() {
    let (mut lsp, gate) = Lsp::new_gated();
    lsp.initialize();
    lsp.write("tools/BUILD", KWARGS_BUILD);
    // Opened, and so evaluated, before the drivers land; never edited after.
    let early = lsp.open(
        "tools/BUILD",
        &KWARGS_BUILD.replace("lib(\"a\"", "li│b(\"a\""),
    );
    let doc = lsp.open("user/BUILD", "x = [\"//tools:│\"]\n");
    // Both opens are handled before the gate opens.
    lsp.barrier();
    assert_eq!(
        reason(&lsp.explain(&doc)).as_deref(),
        Some("providers_loading")
    );
    gate.release();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while reason(&lsp.explain(&doc)).is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the registry never landed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        labels(&lsp.completion(&doc)),
        vec!["//tools:a"],
        "the listing evaluates with the drivers that landed"
    );
    // The early document was re-evaluated as the drivers landed: its
    // diagnostics were republished clean for its version, and its call's
    // provenance, which needs the file to evaluate, is there.
    lsp.barrier();
    let republished = lsp
        .diagnostics
        .iter()
        .filter(|d| d["uri"] == json!(early.uri))
        .count();
    assert!(
        republished >= 2,
        "republished as the drivers landed: {:?}",
        lsp.diagnostics
    );
    let diagnostics = lsp.last_diagnostics(&early).expect("diagnostics published");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let names: Vec<String> = syms(&lsp.document_symbols(&early.uri))
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["//tools:a"], "the call's targets");
}

#[test]
fn completion_and_hover_on_plugin_function() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = heph.fs.│\n");
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), vec!["join"]);
    let join = item(&result, "join");
    assert_eq!(join["documentation"]["kind"], json!("markdown"), "{join}");

    let doc = lsp.open("hover/BUILD", "x = heph.fs.jo│in(\"a\", \"b\")\n");
    let hover = lsp.hover(&doc);
    assert_eq!(hover["contents"]["kind"], json!("markdown"));
    // One doc format for both features.
    assert_eq!(
        hover["contents"]["value"], join["documentation"]["value"],
        "hover and completion render the same doc"
    );
    assert!(hover_text(&hover).contains("Join two path segments."));
}

#[test]
fn completion_and_definition_on_colon_and_slash_addresses() {
    let mut lsp = Lsp::workspace();
    let doc = lsp.open("BUILD", "target(name = \"x\", deps = [\"//lib:│\"])\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["//lib:util"]);
    let doc = lsp.open("pkgs/BUILD", "target(name = \"x\", deps = [\"//l│\"])\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["//lib"]);

    // A relative `:name` completes as well as resolves.
    let doc = lsp.open(
        "lib/BUILD",
        "# lib\ntarget(name = \"util\", driver = \"exec\", cmd = \"true\")\ntarget(name = \"y\", deps = [\":│\"])\n",
    );
    let result = lsp.completion(&doc);
    assert!(has(&result, ":util") && has(&result, ":y"), "{result}");

    let doc = lsp.open(
        "def/BUILD",
        "target(name = \"x\", deps = [\"//lib:u│til\"])\n",
    );
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(lsp.uri("lib/BUILD"), 1)], "the target's line");

    let base = lsp.open("lib/BUILD", "x = 1\n");
    let doc = lsp.change(
        &base,
        "# lib\ntarget(name = \"util\", driver = \"exec\", cmd = \"true\")\ntarget(name = \"y\", deps = [\":ut│il\"])\n",
    );
    let found = targets(&lsp.definition(&doc));
    assert_eq!(
        found,
        vec![(lsp.uri("lib/BUILD"), 1)],
        "relative resolves too"
    );
}

/// A target a helper declares has no `name = "…"` of its own to land on:
/// definition goes to the call in the package that declared it, found by
/// evaluating the package — a local helper with a positional name, a loaded
/// one, and a name the helper computes.
#[test]
fn definition_on_an_address_lands_on_the_declaring_call() {
    let mut lsp = Lsp::workspace();
    lsp.write(
        "defs/rules.star",
        "def gqlgen(name = \"gqlgen\"):\n    return target(\n        name = name,\n        driver = \"exec\",\n        scratch = [target(name = \"_\" + name + \"_cache\", driver = \"exec\")],\n    )\n",
    );
    lsp.write(
        "tools/heph/BUILD",
        "load(\"//defs/rules.star\", \"gqlgen\")\n\ndef tool(name):\n    return target(name = name, driver = \"exec\", cmd = \"true\")\n\ntool(\"go\")\ntool(\"gofumpt\")\n\ngqlgen()\n",
    );
    for (addr, line) in [
        ("//tools/heph:g│o", 5),
        ("//tools/heph:gof│umpt", 6),
        ("//tools/heph:gql│gen", 8),
        ("//tools/heph:_gqlgen_c│ache", 8),
    ] {
        let doc = lsp.open(
            "user/BUILD",
            &format!("def g():\n    return target(name = \"x\", tools = [\"{addr}\"])\n"),
        );
        let found = targets(&lsp.definition(&doc));
        assert_eq!(found, vec![(lsp.uri("tools/heph/BUILD"), line)], "{addr}");
    }

    // `:name` in the open document, declared by a helper the document defines.
    let doc = lsp.open(
        "here/BUILD",
        "def tool(name):\n    return target(name = name, driver = \"exec\", deps = [\":t│wo\"])\n\ntool(\"one\")\ntool(\"two\")\n",
    );
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(lsp.uri("here/BUILD"), 4)], "relative");
}

/// A package that does not evaluate still answers from its tokens: the
/// `name = "…"` line, then the BUILD file itself.
#[test]
fn definition_on_an_address_in_a_package_that_fails_to_evaluate() {
    let mut lsp = Lsp::start();
    lsp.write(
        "broken/BUILD",
        "fail(\"boom\")\ntarget(name = \"util\", driver = \"exec\")\ntool(\"go\")\n",
    );
    for (addr, line) in [("//broken:ut│il", 1), ("//broken:g│o", 0)] {
        let doc = lsp.open("user/BUILD", &format!("x = [\"{addr}\"]\n"));
        let found = targets(&lsp.definition(&doc));
        assert_eq!(found, vec![(lsp.uri("broken/BUILD"), line)], "{addr}");
    }
}

#[test]
fn definition_on_load_symbol_lands_on_the_def_line() {
    let mut lsp = Lsp::start();
    lsp.write(
        "lib/BUILD",
        "# helpers\n\ndef make_name(s):\n    return s\n",
    );
    let doc = lsp.open(
        "BUILD",
        "load(\"//lib\", \"make_name\")\n\ntarget(name = make_│name(\"t\"))\n",
    );
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(lsp.uri("lib/BUILD"), 2)], "the def line");

    // And from the symbol inside the load statement.
    let doc = lsp.open("in_load/BUILD", "load(\"//lib\", \"make_n│ame\")\n");
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(lsp.uri("lib/BUILD"), 2)], "the def line");
}

#[test]
fn rebound_target_gets_no_heph_schema_in_any_feature() {
    let mut lsp = Lsp::start();
    let src =
        "def target(**kw):\n    pass\n\ntarget(name = \"x\", driver = \"exec\", bogus = 1, │)\n";
    let doc = lsp.open("BUILD", src);
    let result = lsp.completion(&doc);
    assert!(heph_items(&result).is_empty(), "completion: {result}");
    let explained = lsp.explain(&doc);
    assert_eq!(reason(&explained).as_deref(), Some("callee_rebound"));

    let hover_doc = lsp.open(
        "hover/BUILD",
        &src.replace("│", "")
            .replacen("target(name", "tar│get(name", 1),
    );
    let text = hover_text(&lsp.hover(&hover_doc));
    assert!(!text.contains("cmd"), "hover: {text}");

    lsp.barrier();
    let flagged = lsp
        .last_diagnostics(&doc)
        .unwrap_or_default()
        .iter()
        .any(|d| d["message"].as_str().is_some_and(|m| m.contains("bogus")));
    assert!(
        !flagged,
        "diagnostics skip a rebound target: {:?}",
        lsp.diagnostics
    );
}

#[test]
fn every_heph_item_carries_a_text_edit_and_markdown_doc() {
    let mut lsp = Lsp::workspace();
    let cases = [
        "target(name = \"x\", driver = \"exec\", │)\n",
        "provider_state(provider = \"go\", │)\n",
        "target(name = \"x\", driver = \"│\")\n",
        "target(name = \"x\", driver = │)\n",
        "provider_state(provider = \"│\")\n",
        "x = heph.│\n",
        "x = heph.fs.│\n",
        "target(name = \"x\", deps = [\"//lib:│\"])\n",
        "target(name = \"x\", deps = [\"//│\"])\n",
        "load(\"//│\", \"x\")\n",
        "load(\"//x:y.star\", \"│\")\n",
    ];
    for (i, case) in cases.iter().enumerate() {
        let doc = lsp.open(&format!("c{i}/BUILD"), case);
        let result = lsp.completion(&doc);
        let all = items(&result);
        assert!(!all.is_empty(), "{case:?}: {result}");
        let kinds: std::collections::HashSet<String> =
            all.iter().map(|i| i["kind"].to_string()).collect();
        assert_eq!(kinds.len(), 1, "one kind per site: {case:?}: {result}");
        for item in &all {
            assert!(is_heph(item), "sortText 0_<name>: {case:?}: {item}");
            assert!(item["textEdit"]["newText"].is_string(), "{case:?}: {item}");
            assert!(item["filterText"].is_string(), "{case:?}: {item}");
            assert_eq!(
                item["documentation"]["kind"],
                json!("markdown"),
                "{case:?}: {item}"
            );
        }
    }
}

#[test]
fn initialize_keeps_stock_capabilities_and_adds_formatting() {
    let mut lsp = Lsp::new();
    let result = lsp.initialize();
    let caps = &result["capabilities"];
    assert_eq!(caps["documentFormattingProvider"], json!(true), "{caps}");
    // The stock capabilities survive.
    assert_eq!(caps["hoverProvider"], json!(true), "{caps}");
    assert!(caps["definitionProvider"].is_object(), "{caps}");
    // Full sync, and `didSave`, which drops the saved package's listing.
    assert_eq!(
        caps["textDocumentSync"],
        json!({"openClose": true, "change": 1, "save": true}),
        "full sync with saves: {caps}"
    );
    // Trigger characters are declared once, extended rather than overwritten.
    assert_eq!(
        caps["completionProvider"]["triggerCharacters"],
        json!([".", "\"", "'", "/", ":"]),
        "{caps}"
    );
    assert_eq!(caps["positionEncoding"], json!("utf-16"), "{caps}");
    assert_eq!(caps["documentSymbolProvider"], json!(true), "{caps}");
}

/// A document symbol reduced to what an editor shows.
#[derive(Debug, PartialEq)]
struct Sym {
    name: String,
    detail: String,
    kind: u64,
    /// `[start line, start char, end line, end char]`.
    range: [u64; 4],
    children: Vec<String>,
}

fn sym(name: &str, detail: &str, kind: u64, range: [u64; 4], children: &[&str]) -> Sym {
    Sym {
        name: name.to_string(),
        detail: detail.to_string(),
        kind,
        range,
        children: children.iter().map(|c| c.to_string()).collect(),
    }
}

fn syms(result: &Value) -> Vec<Sym> {
    let num = |v: &Value| v.as_u64().unwrap_or_else(|| panic!("a number: {v}"));
    let text = |v: &Value| {
        v.as_str()
            .unwrap_or_else(|| panic!("a string: {v}"))
            .to_string()
    };
    result
        .as_array()
        .unwrap_or_else(|| panic!("an array of symbols: {result}"))
        .iter()
        .map(|s| {
            let (start, end) = (&s["range"]["start"], &s["range"]["end"]);
            assert_eq!(s["range"], s["selectionRange"], "{s}");
            let children = s["children"]
                .as_array()
                .map(|cs| {
                    cs.iter()
                        .map(|c| {
                            assert_eq!(c["range"], s["range"], "inside its parent: {c}");
                            text(&c["name"])
                        })
                        .collect()
                })
                .unwrap_or_default();
            Sym {
                name: text(&s["name"]),
                detail: text(&s["detail"]),
                kind: num(&s["kind"]),
                range: [
                    num(&start["line"]),
                    num(&start["character"]),
                    num(&end["line"]),
                    num(&end["character"]),
                ],
                children,
            }
        })
        .collect()
}

const FUNCTION: u64 = 12;
const OBJECT: u64 = 19;

#[test]
fn document_symbols_list_each_declared_target() {
    let mut lsp = Lsp::start();
    // The loaded `target()` call sits on line 1 of its own file: it must not
    // show up as a symbol of the BUILD file.
    lsp.write(
        "defs/rules.star",
        "def tool(name):\n    return target(name = name, driver = \"exec\")\n",
    );
    let doc = lsp.open(
        "app/BUILD",
        "load(\"//defs/rules.star\", \"tool\")\n\
         \n\
         def pair(prefix):\n    \
             target(name = prefix + \"_a\", driver = \"exec\")\n    \
             target(name = prefix + \"_b\", driver = \"exec\")\n\
         \n\
         pair(\"p\")\n\
         tool(\"go\")\n\
         s = \"🙂\"; target(name = \"emoji\", driver = \"exec\")\n\
         for n in [\"x\", \"y\"]:\n    \
             target(name = n, driver = \"exec\")\n\
         target(\n    name = \"multi\",\n    driver = \"exec\",\n)\n",
    );
    assert_eq!(
        syms(&lsp.document_symbols(&doc.uri)),
        vec![
            // A macro that declared two targets: grouped under the call.
            sym(
                "pair(\"p\")",
                "2 targets",
                FUNCTION,
                [6, 0, 6, 9],
                &["//app:p_a", "//app:p_b"],
            ),
            // A loaded macro that declared one: flat, named by the address.
            sym("//app:go", "tool(\"go\")", OBJECT, [7, 0, 7, 10], &[]),
            // The emoji is two UTF-16 units: the range is in the client's.
            sym(
                "//app:emoji",
                "target(name = \"emoji\", driver = \"exec\")",
                OBJECT,
                [8, 10, 8, 49],
                &[],
            ),
            // A loop: one call site, two targets.
            sym(
                "target(name = n, driver = \"exec\")",
                "2 targets",
                FUNCTION,
                [10, 4, 10, 37],
                &["//app:x", "//app:y"],
            ),
            // A call over several lines: its label on one.
            sym(
                "//app:multi",
                "target(name = \"multi\", driver = \"exec\")",
                OBJECT,
                [11, 0, 14, 1],
                &[],
            ),
        ]
    );
}

/// A document that does not evaluate answers no call sites, not the last good
/// evaluation's spans (only the listed targets, read from disk); fixing it
/// brings the symbols back. A document that is not open has none.
#[test]
fn document_symbols_follow_the_last_evaluation() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"a\", driver = \"exec\")\n");
    assert_eq!(syms(&lsp.document_symbols(&doc.uri)).len(), 1);

    let broken = lsp.change(
        &doc,
        "fail(\"boom\")\ntarget(name = \"a\", driver = \"exec\")\n",
    );
    assert_eq!(
        syms(&lsp.document_symbols(&broken.uri)),
        vec![listed_container(&["//:a"])]
    );

    let fixed = lsp.change(
        &broken,
        "target(name = \"a\", driver = \"exec\")\ntarget(name = \"b\", driver = \"exec\")\n",
    );
    let names: Vec<String> = syms(&lsp.document_symbols(&fixed.uri))
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["//:a", "//:b"]);

    lsp.close(&fixed);
    assert_eq!(lsp.document_symbols(&fixed.uri), json!([]));
    lsp.write("other/BUILD", "target(name = \"c\", driver = \"exec\")\n");
    let unopened = lsp.uri("other/BUILD");
    assert_eq!(lsp.document_symbols(&unopened), json!([]));
}

const NAMESPACE: u64 = 3;

/// The `Listed targets` container holding `addrs`.
fn listed_container(addrs: &[&str]) -> Sym {
    sym(
        "Listed targets",
        &format!("{} targets", addrs.len()),
        NAMESPACE,
        [0, 0, 0, 0],
        addrs,
    )
}

/// `app/BUILD`'s one call site: `target(name = "x", …)` on line 0.
fn app_x() -> Sym {
    sym(
        "//app:x",
        "target(name = \"x\", driver = \"exec\")",
        OBJECT,
        [0, 0, 0, 35],
        &[],
    )
}

/// What the engine lists in the package and no call in the buffer declares
/// comes first, in one container, sorted; a listed target the buffer declares
/// stays a call-site symbol only.
#[test]
fn listed_container_holds_only_the_targets_the_buffer_does_not_declare() {
    let mut lsp = Lsp::start();
    lsp.listed.add("app", &["gen_b", "x", "gen_a"]);
    let doc = lsp.open("app/BUILD", APP_BUILD);
    assert_eq!(
        syms(&lsp.document_symbols(&doc.uri)),
        vec![listed_container(&["//app:gen_a", "//app:gen_b"]), app_x()]
    );
}

#[test]
fn no_listed_container_when_the_listing_adds_nothing() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("app/BUILD", APP_BUILD);
    assert_eq!(syms(&lsp.document_symbols(&doc.uri)), vec![app_x()]);
}

/// A `.star` file is no package's BUILD file: it gets no container, and the
/// engine is not even asked.
#[test]
fn a_star_file_gets_no_listed_container() {
    let mut lsp = Lsp::start();
    lsp.listed.add("defs", &["gen"]);
    let doc = lsp.open(
        "defs/rules.star",
        "def tool(name):\n    return target(name = name, driver = \"exec\")\n",
    );
    assert_eq!(lsp.document_symbols(&doc.uri), json!([]));
    assert_eq!(lsp.listed.target_calls(), 0);
}

/// A buffer that does not evaluate places nothing, so its container holds
/// every listed target: the outline keeps working from disk while the buffer
/// is broken.
#[test]
fn a_broken_buffer_lists_every_target_in_the_container() {
    let mut lsp = Lsp::start();
    lsp.listed.add("app", &["gen"]);
    let doc = lsp.open("app/BUILD", APP_BUILD);
    let broken = lsp.change(&doc, "fail(\"boom\")\n");
    assert_eq!(
        syms(&lsp.document_symbols(&broken.uri)),
        vec![listed_container(&["//app:gen", "//app:x"])]
    );
}

/// A listing read after the buffer changed on disk: a document's outline
/// follows a save.
#[test]
fn listed_container_follows_a_save() {
    let mut lsp = Lsp::new_cached();
    lsp.initialize();
    let doc = lsp.open("app/BUILD", APP_BUILD);
    assert_eq!(syms(&lsp.document_symbols(&doc.uri)), vec![app_x()]);
    // On disk only: the buffer still declares `x` alone.
    lsp.write("app/BUILD", APP_BUILD_XY);
    assert_eq!(syms(&lsp.document_symbols(&doc.uri)), vec![app_x()]);
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": doc.uri}}),
    );
    assert_eq!(
        syms(&lsp.document_symbols(&doc.uri)),
        vec![listed_container(&["//app:y"]), app_x()]
    );
}

#[test]
fn colon_trigger_completes_only_in_address_shaped_strings() {
    let mut lsp = Lsp::workspace();
    let doc = lsp.open("BUILD", "x = [\"//lib:│\"]\n");
    assert_eq!(
        labels(&lsp.completion_triggered(&doc, ":")),
        vec!["//lib:util"]
    );

    let doc = lsp.open("dict/BUILD", "LOCAL = 1\nx = {\"a\":│}\n");
    assert_eq!(
        lsp.completion_triggered(&doc, ":"),
        json!([]),
        "dict-literal colon"
    );

    let doc = lsp.open("prose/BUILD", "x = \"a:│b\"\n");
    assert_eq!(lsp.completion_triggered(&doc, ":"), json!([]), "prose");

    // A `/` outside a string likewise.
    let doc = lsp.open("slash/BUILD", "LOCAL = 1\nx = 4 /│\n");
    assert_eq!(lsp.completion_triggered(&doc, "/"), json!([]), "division");
}

#[test]
fn site_request_before_did_open_is_stock() {
    let mut lsp = Lsp::start();
    let uri = lsp.uri("BUILD");
    let result = lsp.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(result, json!([]));
    let doc = lsp.open("BUILD", "│");
    assert_eq!(kind(&lsp.explain(&doc)), "none", "empty document");
}

// ---------------------------------------------------------------------------
// Listing through the engine: every provider, cached, with progress.
// ---------------------------------------------------------------------------

/// `app/BUILD`: one target, `x`, on line 0.
const APP_BUILD: &str = "target(name = \"x\", driver = \"exec\")\n";
/// `app/BUILD` with a second target, `y`.
const APP_BUILD_XY: &str =
    "target(name = \"x\", driver = \"exec\")\ntarget(name = \"y\", driver = \"exec\")\n";

/// Address completion lists through the engine: a package only another
/// provider lists, with no BUILD file, completes, and so do its targets.
#[test]
fn address_completion_offers_a_package_with_no_build_file() {
    let mut lsp = Lsp::start();
    lsp.listed.add("gen/x", &["a", "b"]);
    let doc = lsp.open("BUILD", "x = [\"//│\"]\n");
    // `//` itself is the root package, this BUILD file's.
    assert_eq!(labels(&lsp.completion(&doc)), vec!["//", "//gen/x"]);
    let doc = lsp.change(&doc, "x = [\"//gen/x:│\"]\n");
    assert_eq!(
        labels(&lsp.completion(&doc)),
        vec!["//gen/x:a", "//gen/x:b"]
    );
}

/// A root BUILD file completing `//app:`, with `app/BUILD` written as
/// `app_build`: the completion lists `app`'s targets.
fn complete_app_targets(lsp: &mut Lsp, app_build: &str, params: Option<Value>) -> Vec<String> {
    lsp.write("app/BUILD", app_build);
    let doc = lsp.open("BUILD", "x = [\"//app:│\"]\n");
    let mut at = lsp.at(&doc);
    if let Some(Value::Object(extra)) = params {
        at.as_object_mut().expect("params").extend(extra);
    }
    labels(&lsp.request("textDocument/completion", at))
}

/// The `$/progress` values received, as (token, kind) pairs.
fn progress_kinds(lsp: &Lsp) -> Vec<(Value, String)> {
    lsp.progress
        .iter()
        .map(|p| {
            let kind = p["value"]["kind"].as_str().expect("progress kind");
            (p["token"].clone(), kind.to_string())
        })
        .collect()
}

/// `token`'s begin, then its end.
fn begin_end(token: Value) -> Vec<(Value, String)> {
    vec![
        (token.clone(), "begin".to_string()),
        (token, "end".to_string()),
    ]
}

/// A client that advertised `window.workDoneProgress` is asked to create a
/// token, then sees the listing begin and end on it.
#[test]
fn listing_progress_on_a_token_the_server_creates() {
    let mut lsp = Lsp::new();
    lsp.initialize_with(json!({"window": {"workDoneProgress": true}}));
    assert_eq!(complete_app_targets(&mut lsp, APP_BUILD, None), ["//app:x"]);
    let creates: Vec<&Request> = lsp
        .server_requests
        .iter()
        .filter(|r| r.method == "window/workDoneProgress/create")
        .collect();
    assert_eq!(creates.len(), 1, "{:?}", lsp.server_requests);
    let token = creates[0].params["token"].clone();
    assert_eq!(progress_kinds(&lsp), begin_end(token));
}

/// A request's own `workDoneToken` carries the listing's progress, and the
/// server creates none.
#[test]
fn listing_progress_on_the_request_token() {
    let mut lsp = Lsp::start();
    let token = json!({"workDoneToken": "tok-1"});
    assert_eq!(
        complete_app_targets(&mut lsp, APP_BUILD, Some(token)),
        ["//app:x"]
    );
    assert!(lsp.server_requests.is_empty(), "{:?}", lsp.server_requests);
    assert_eq!(progress_kinds(&lsp), begin_end(json!("tok-1")));
}

/// Neither a token nor the capability: no progress at all.
#[test]
fn no_listing_progress_without_a_token_or_the_capability() {
    let mut lsp = Lsp::start();
    assert_eq!(complete_app_targets(&mut lsp, APP_BUILD, None), ["//app:x"]);
    assert_eq!(lsp.listed.target_calls(), 1, "the listing ran");
    assert!(lsp.progress.is_empty(), "{:?}", lsp.progress);
    assert!(lsp.server_requests.is_empty(), "{:?}", lsp.server_requests);
}

/// A listing is reused within its lifetime, even after the disk changed; a
/// save in the package lists it again, from disk.
#[test]
fn a_listing_is_cached_until_the_package_is_saved() {
    let mut lsp = Lsp::new_cached();
    lsp.initialize();
    assert_eq!(complete_app_targets(&mut lsp, APP_BUILD, None), ["//app:x"]);
    assert_eq!(lsp.listed.target_calls(), 1);

    assert_eq!(
        complete_app_targets(&mut lsp, APP_BUILD_XY, None),
        ["//app:x"],
        "served from the cache"
    );
    assert_eq!(lsp.listed.target_calls(), 1);

    let app = lsp.uri("app/BUILD");
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": app}}),
    );
    assert_eq!(
        complete_app_targets(&mut lsp, APP_BUILD_XY, None),
        ["//app:x", "//app:y"]
    );
    assert_eq!(lsp.listed.target_calls(), 2, "the save dropped the listing");
}

// ---------------------------------------------------------------------------
// The site kind × feature matrix: every cell asserted, or asserted null.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Feature {
    Items,
    Hover,
    Definition,
}

fn matrix(site: &str, feature: Feature) {
    let mut lsp = Lsp::workspace();
    let fixture = match site {
        "callee" => "tar│get(name = \"x\", driver = \"exec\")\n",
        "driver_value" => "target(name = \"x\", driver = \"ex│ec\")\n",
        "provider_value" => "provider_state(provider = \"g│o\")\n",
        "field_value" => "target(name = \"x\", driver = \"exec\", workdir = \"tree_p│\")\n",
        "target_key" => "target(name = \"x\", driver = \"exec\", c│md = \"true\")\n",
        "state_key" => "provider_state(provider = \"go\", go_codegen_r│oot = True)\n",
        "plugin_namespace" => "x = heph.f│s\n",
        "plugin_member" => "x = heph.fs.jo│in(\"a\", \"b\")\n",
        "address" => "target(name = \"x\", deps = [\"//lib:ut│il\"])\n",
        "load_path" => "load(\"//l│ib\", \"make_name\")\n",
        "load_symbol" => "load(\"//x:y.star\", \"fo│o\")\n",
        "none" => "MY_CMD = \"x\"\ntarget(name = \"x\", cmd = MY_C│MD)\n",
        "arg_key" => {
            "def helper(alpha, beta = 1):\n    pass\n\nBEX = 1\nhelper(alpha = 1, be│ta = 2)\n"
        }
        other => panic!("unknown site {other}"),
    };
    let doc = lsp.open("m/BUILD", fixture);
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), site, "{explained}");
    match feature {
        Feature::Items => {
            let result = lsp.completion(&doc);
            assert!(result.is_array(), "always an array: {result}");
            let expected: &[&str] = match site {
                "callee" | "none" => {
                    assert!(heph_items(&result).is_empty(), "stock passes: {result}");
                    if site == "none" {
                        assert!(has(&result, "MY_CMD"), "{result}");
                    }
                    return;
                }
                "arg_key" => {
                    // Prepend: the parameter first, the stock items after.
                    let heph: Vec<Value> = heph_items(&result);
                    assert_eq!(heph.len(), 1, "{result}");
                    assert_eq!(heph[0]["label"], json!("beta"));
                    assert_eq!(items(&result)[0], heph[0], "ranked first");
                    assert!(has(&result, "BEX"), "{result}");
                    return;
                }
                "driver_value" => &["exec"],
                "provider_value" => &["go"],
                "field_value" => &["tree_package"],
                "target_key" => &["cmd"],
                "state_key" => &["go_codegen_root"],
                "plugin_namespace" => &["fs"],
                "plugin_member" => &["join"],
                "address" => &["//lib:util"],
                "load_path" => &["//lib"],
                "load_symbol" => &["foo"],
                _ => unreachable!(),
            };
            assert_eq!(labels(&result), expected, "{result}");
        }
        Feature::Hover => {
            let hover = lsp.hover(&doc);
            let needle = match site {
                "callee" => Some("cmd"),
                "driver_value" => Some("**`exec`** driver"),
                "provider_value" => Some("go_codegen_root"),
                "target_key" => Some("Command line to run."),
                "state_key" => Some("Mark this package as a Go codegen root."),
                "plugin_member" => Some("Join two path segments."),
                // Stock passes through; it has nothing on a keyword name.
                "arg_key" => None,
                "field_value" => {
                    // Stock, as for `none`: the evaluation's targets, and no
                    // heph schema doc for the field.
                    assert!(!hover_text(&hover).contains("Where the program"), "{hover}");
                    return;
                }
                "plugin_namespace" | "address" | "load_path" | "load_symbol" => None,
                "none" => {
                    // Stock: an undocumented assignment has no hover, and no
                    // heph schema leaks in.
                    assert!(!hover_text(&hover).contains("Command line"), "{hover}");
                    return;
                }
                _ => unreachable!(),
            };
            match needle {
                Some(n) => assert!(hover_text(&hover).contains(n), "{site}: {hover}"),
                None => assert!(hover.is_null(), "{site}: heph has no hover: {hover}"),
            }
        }
        Feature::Definition => {
            let found = targets(&lsp.definition(&doc));
            let expected = match site {
                "address" => vec![(lsp.uri("lib/BUILD"), 1)],
                "load_path" => vec![(lsp.uri("lib/BUILD"), 0)],
                "load_symbol" => vec![(lsp.uri("x/y.star"), 0)],
                "none" => vec![(doc.uri.clone(), 0)],
                _ => Vec::new(),
            };
            assert_eq!(found, expected, "{site}");
        }
    }
}

#[test]
fn matrix_callee_items() {
    matrix("callee", Feature::Items);
}
#[test]
fn matrix_callee_hover() {
    matrix("callee", Feature::Hover);
}
#[test]
fn matrix_callee_definition() {
    matrix("callee", Feature::Definition);
}
#[test]
fn matrix_driver_value_items() {
    matrix("driver_value", Feature::Items);
}
#[test]
fn matrix_driver_value_hover() {
    matrix("driver_value", Feature::Hover);
}
#[test]
fn matrix_driver_value_definition() {
    matrix("driver_value", Feature::Definition);
}
#[test]
fn matrix_field_value_items() {
    matrix("field_value", Feature::Items);
}
#[test]
fn matrix_field_value_hover() {
    matrix("field_value", Feature::Hover);
}
#[test]
fn matrix_field_value_definition() {
    matrix("field_value", Feature::Definition);
}
#[test]
fn matrix_provider_value_items() {
    matrix("provider_value", Feature::Items);
}
#[test]
fn matrix_provider_value_hover() {
    matrix("provider_value", Feature::Hover);
}
#[test]
fn matrix_provider_value_definition() {
    matrix("provider_value", Feature::Definition);
}
#[test]
fn matrix_target_key_items() {
    matrix("target_key", Feature::Items);
}
#[test]
fn matrix_target_key_hover() {
    matrix("target_key", Feature::Hover);
}
#[test]
fn matrix_target_key_definition() {
    matrix("target_key", Feature::Definition);
}
#[test]
fn matrix_state_key_items() {
    matrix("state_key", Feature::Items);
}
#[test]
fn matrix_state_key_hover() {
    matrix("state_key", Feature::Hover);
}
#[test]
fn matrix_state_key_definition() {
    matrix("state_key", Feature::Definition);
}
#[test]
fn matrix_plugin_namespace_items() {
    matrix("plugin_namespace", Feature::Items);
}
#[test]
fn matrix_plugin_namespace_hover() {
    matrix("plugin_namespace", Feature::Hover);
}
#[test]
fn matrix_plugin_namespace_definition() {
    matrix("plugin_namespace", Feature::Definition);
}
#[test]
fn matrix_plugin_member_items() {
    matrix("plugin_member", Feature::Items);
}
#[test]
fn matrix_plugin_member_hover() {
    matrix("plugin_member", Feature::Hover);
}
#[test]
fn matrix_plugin_member_definition() {
    matrix("plugin_member", Feature::Definition);
}
#[test]
fn matrix_address_items() {
    matrix("address", Feature::Items);
}
#[test]
fn matrix_address_hover() {
    matrix("address", Feature::Hover);
}
#[test]
fn matrix_address_definition() {
    matrix("address", Feature::Definition);
}
#[test]
fn matrix_load_path_items() {
    matrix("load_path", Feature::Items);
}
#[test]
fn matrix_load_path_hover() {
    matrix("load_path", Feature::Hover);
}
#[test]
fn matrix_load_path_definition() {
    matrix("load_path", Feature::Definition);
}
#[test]
fn matrix_load_symbol_items() {
    matrix("load_symbol", Feature::Items);
}
#[test]
fn matrix_load_symbol_hover() {
    matrix("load_symbol", Feature::Hover);
}
#[test]
fn matrix_load_symbol_definition() {
    matrix("load_symbol", Feature::Definition);
}
#[test]
fn matrix_arg_key_items() {
    matrix("arg_key", Feature::Items);
}
#[test]
fn matrix_arg_key_hover() {
    matrix("arg_key", Feature::Hover);
}
#[test]
fn matrix_arg_key_definition() {
    matrix("arg_key", Feature::Definition);
}
#[test]
fn matrix_none_items() {
    matrix("none", Feature::Items);
}
#[test]
fn matrix_none_hover() {
    matrix("none", Feature::Hover);
}
#[test]
fn matrix_none_definition() {
    matrix("none", Feature::Definition);
}

// ---------------------------------------------------------------------------
// The merge policy.
// ---------------------------------------------------------------------------

/// Wherever heph knows the answer it replaces the stock one, and elsewhere the
/// stock one passes untouched. (The one prepend site, a call's keyword names,
/// has its own tests above.)
#[test]
fn merge_replace_sites_drop_stock_and_append_sites_keep_it() {
    let mut lsp = Lsp::workspace();
    let prelude = "MY_LOCAL = 1\n";
    for (i, replace) in [
        "target(│)\n",
        "target(name = \"x\", driver = \"│\")\n",
        "x = heph.│\n",
        "x = [\"//lib:│\"]\n",
    ]
    .iter()
    .enumerate()
    {
        let doc = lsp.open(&format!("r{i}/BUILD"), &format!("{prelude}{replace}"));
        let result = lsp.completion(&doc);
        assert!(!items(&result).is_empty(), "{replace:?}");
        assert!(
            items(&result).iter().all(is_heph),
            "replace: only heph items at {replace:?}: {result}"
        );
        assert!(!has(&result, "MY_LOCAL"), "{replace:?}");
    }
    for (i, pass) in ["x = MY_│\n", "target(name = MY_│)\n"].iter().enumerate() {
        let doc = lsp.open(&format!("p{i}/BUILD"), &format!("{prelude}{pass}"));
        let result = lsp.completion(&doc);
        assert!(
            has(&result, "MY_LOCAL"),
            "pass through at {pass:?}: {result}"
        );
        assert!(heph_items(&result).is_empty(), "{pass:?}: {result}");
    }
}

#[test]
fn merge_filters_by_prefix_and_dedupes_by_label() {
    let mut lsp = Lsp::workspace();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"go_b│\")\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["go_binary"]);
    // A key present twice in the call is still excluded once, and no label is
    // ever doubled.
    let doc = lsp.open(
        "dup/BUILD",
        "target(name = \"a\", name = \"b\", driver = \"exec\", │)\n",
    );
    let got = labels(&lsp.completion(&doc));
    let mut unique = got.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(got.len(), unique.len(), "{got:?}");
    assert!(!got.contains(&"name".to_string()));
}

#[test]
fn text_edit_covers_token_with_and_without_closing_quote() {
    let mut lsp = Lsp::start();
    let closed = lsp.open("a/BUILD", "target(name = \"x\", driver = \"ex│\")\n");
    let open = lsp.open("b/BUILD", "target(name = \"x\", driver = \"ex│\n");
    let closed_item = item(&lsp.completion(&closed), "exec");
    let open_item = item(&lsp.completion(&open), "exec");
    // Applied, both leave the same line: the auto-paired quote is not doubled
    // and the missing one is supplied.
    assert_eq!(
        apply(&closed.text, &closed_item),
        "target(name = \"x\", driver = \"exec\")\n"
    );
    assert_eq!(
        apply(&open.text, &open_item),
        "target(name = \"x\", driver = \"exec\"\n"
    );
    // The same edit start: the opening quote's side of the value.
    let start = |d: &Doc, i: &Value| byte_of(&d.text, &i["textEdit"]["range"]["start"]);
    assert_eq!(start(&open, &open_item) + 1, start(&closed, &closed_item));
}

#[test]
fn completion_is_always_an_array_marked_complete() {
    let mut lsp = Lsp::workspace();
    for (i, fixture) in [
        "target(│)\n",
        "x = MY│\n",
        "tar│get()\n",
        "x = \"oops│\n",
        "\"\"\"\n│",
        "load(\"//│\")\n",
    ]
    .iter()
    .enumerate()
    {
        let doc = lsp.open(&format!("a{i}/BUILD"), fixture);
        let result = lsp.completion(&doc);
        assert!(result.is_array(), "{fixture:?}: {result}");
    }
    // Past the end of the document, and on an unknown document.
    let doc = lsp.open("end/BUILD", "x = 1\n");
    let past = json!({"textDocument": {"uri": doc.uri}, "position": {"line": 9, "character": 0}});
    assert_eq!(lsp.request("textDocument/completion", past), json!([]));
}

#[test]
fn empty_results_carry_a_reason() {
    let mut lsp = Lsp::start();
    // callee_rebound
    let doc = lsp.open("a/BUILD", "target = None\ntarget(│)\n");
    assert_eq!(
        reason(&lsp.explain(&doc)).as_deref(),
        Some("callee_rebound")
    );
    // in_lex_error, carrying the error's kind, span and line
    let doc = lsp.open("b/BUILD", "x = 1\ny = \"a\\x│ZZ\"\n");
    let explained = lsp.explain(&doc);
    assert_eq!(reason(&explained).as_deref(), Some("in_lex_error"));
    assert_eq!(explained["reason"]["line"], json!(1));
    assert_eq!(explained["reason"]["kind"], json!("other"));
    // not_a_site
    let doc = lsp.open("c/BUILD", "x = 1│\n");
    assert_eq!(reason(&lsp.explain(&doc)).as_deref(), Some("not_a_site"));

    // degraded: call_extent_guessed, with the line it stopped at
    let doc = lsp.open("d/BUILD", "target(dri│\nx = 1\n");
    assert_eq!(
        degraded_entry(&lsp.explain(&doc), "call_extent_guessed")["line"],
        json!(1)
    );
    // edit_to_word_end
    let doc = lsp.open("e/BUILD", "target(driver = \"ex│\n");
    assert!(degraded(&lsp.explain(&doc)).contains(&"edit_to_word_end".to_string()));
    // ast_absent: never parsed
    let doc = lsp.open("f/BUILD", "target(│");
    assert!(degraded(&lsp.explain(&doc)).contains(&"ast_absent".to_string()));
    // ast_stale, with the versions behind
    let doc = lsp.open("g/BUILD", "target()\n");
    let doc = lsp.change(&doc, "target(x\n");
    let doc = lsp.change(&doc, "target(│");
    assert_eq!(
        degraded_entry(&lsp.explain(&doc), "ast_stale")["behind"],
        json!(2)
    );
    // lex_error_before, with its span
    let doc = lsp.open("h/BUILD", "x = \"oops\ntarget(dri│\n");
    assert_eq!(
        degraded_entry(&lsp.explain(&doc), "lex_error_before")["span"],
        json!([4, 9])
    );

    // providers_loading: stock results until the registry snapshot lands.
    let (mut lsp, gate) = Lsp::new_gated();
    lsp.initialize();
    let doc = lsp.open("BUILD", "target(│)\n");
    assert_eq!(
        reason(&lsp.explain(&doc)).as_deref(),
        Some("providers_loading")
    );
    assert!(heph_items(&lsp.completion(&doc)).is_empty());
    gate.release();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while reason(&lsp.explain(&doc)).is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the registry never landed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(has(&lsp.completion(&doc), "driver"));
}

#[test]
fn lexer_error_is_a_token_and_lexing_continues() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"exec\")\n");
    // Mid-edit: the string is unterminated, the call unclosed. No fallback to
    // the last good text: the current tokens answer.
    let doc = lsp.change(&doc, "target(name = \"x\", driver = \"ex│\n    dri\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "driver_value", "{explained}");
    assert_eq!(explained["site"]["call"], json!("target"));
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec"]);
    // The next line still lexes: a key site in the same call, where `driver`
    // already counts as present.
    let doc = lsp.change(&doc, "target(name = \"x\", driver = \"ex\n    lab│\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "target_key", "{explained}");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["labels"]);
}

// ---------------------------------------------------------------------------
// Broken documents (invariant 7): the typing states, one by one.
// ---------------------------------------------------------------------------

#[test]
fn broken_unclosed_call_at_eof_offers_keys() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "MY_LOCAL = 1\ntarget(│");
    assert_eq!(
        labels(&lsp.completion(&doc)),
        TARGET_KEYS,
        "every key, no locals"
    );
}

#[test]
fn broken_unclosed_call_filters_by_prefix() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", dri│");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
    let doc = lsp.open("empty/BUILD", "target(name = \"x\", │");
    let got = labels(&lsp.completion(&doc));
    assert!(!got.contains(&"name".to_string()), "name excluded: {got:?}");
}

#[test]
fn broken_missing_comma_still_resolves() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(\n    name = \"x\"\n    dri│\n)\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
}

#[test]
fn broken_unterminated_string_is_a_driver_site() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "target(name = \"x\", driver = \"ex│\n    cmd = 1,\n",
    );
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), vec!["exec"]);
    let exec = item(&result, "exec");
    let range = &exec["textEdit"]["range"];
    let (s, e) = (
        byte_of(&doc.text, &range["start"]),
        byte_of(&doc.text, &range["end"]),
    );
    assert_eq!(
        &doc.text[s..e],
        "\"ex",
        "covers the quote and the typed run"
    );
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "driver_value", "not an identifier site");
    assert!(degraded(&explained).contains(&"edit_to_word_end".to_string()));
}

#[test]
fn broken_swallowed_paren_keeps_the_call_open() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"ex│)");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "driver_value");
    assert_eq!(explained["site"]["call"], json!("target"));
    let exec = item(&lsp.completion(&doc), "exec");
    let end = byte_of(&doc.text, &exec["textEdit"]["range"]["end"]);
    assert!(
        doc.text[end..].starts_with(')'),
        "the `)` is outside the edit"
    );
}

#[test]
fn broken_unterminated_string_crlf() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"ex│\r\n");
    let exec = item(&lsp.completion(&doc), "exec");
    let end = byte_of(&doc.text, &exec["textEdit"]["range"]["end"]);
    assert_eq!(&doc.text[end..], "\r\n", "the edit stops before the `\\r`");
    let explained = lsp.explain(&doc);
    let token = &explained["site"]["token"];
    let token_end = token[1].as_u64().expect("token end") as usize;
    assert_eq!(&doc.text[token_end..], "\n", "the span includes the `\\r`");
}

#[test]
fn broken_lone_quote_at_eof_offers_every_driver() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"│");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec", "go_binary"]);
    assert_eq!(lsp.explain(&doc)["site"]["prefix"], json!(""));
}

#[test]
fn broken_prefixed_unterminated_string() {
    let mut lsp = Lsp::start();
    for (i, prefix) in ["r", "b"].iter().enumerate() {
        let doc = lsp.open(
            &format!("p{i}/BUILD"),
            &format!("target(name = \"x\", driver = {prefix}\"ex│\n"),
        );
        let result = lsp.completion(&doc);
        assert_eq!(labels(&result), vec!["exec"], "{prefix}");
        let exec = item(&result, "exec");
        let s = byte_of(&doc.text, &exec["textEdit"]["range"]["start"]);
        assert_eq!(
            &doc.text[s..s + 1],
            *prefix,
            "the span opens at the prefix letter"
        );
    }
}

/// The fixture is `driver = "don't│` rather than the spec's `name = …`: a
/// `name` value is not a site, so its prefix would not be observable.
#[test]
fn broken_apostrophe_inside_unterminated_string() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(driver = \"don't│\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "driver_value", "{explained}");
    assert_eq!(
        explained["site"]["prefix"],
        json!("don't"),
        "the nested ' is merged"
    );
}

#[test]
fn broken_quote_typed_before_a_string_flips_parity() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", driver = \"│\"exec\"\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "driver_value");
    assert_eq!(explained["site"]["prefix"], json!(""));
    assert_eq!(labels(&lsp.completion(&doc)), vec!["exec", "go_binary"]);
    lsp.barrier();
    assert!(lsp.last_diagnostics(&doc).is_some_and(|d| !d.is_empty()));
}

#[test]
fn broken_invalid_escape_costs_the_rest_of_its_line() {
    let mut lsp = Lsp::start();
    let src = "target(driver = \"ex\\xZZ\", na│)\n    lab\n";
    let doc = lsp.open("BUILD", src);
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "none");
    assert_eq!(reason(&explained).as_deref(), Some("in_lex_error"));
    let span = &explained["reason"]["span"];
    let (s, e) = (
        span[0].as_u64().unwrap() as usize,
        span[1].as_u64().unwrap() as usize,
    );
    assert!(
        doc.text[s..e].starts_with("\\x"),
        "the root cause, the escape: {explained}"
    );
    // The published diagnostic points at the escape too, not the re-opened
    // string.
    lsp.barrier();
    let diags = lsp.last_diagnostics(&doc).unwrap_or_default();
    let escape_col = doc.text.find("\\x").unwrap();
    assert!(
        diags
            .iter()
            .any(|d| d["range"]["start"]["character"] == json!(escape_col)),
        "{diags:?}"
    );
    let reopened_col = doc.text.find("\", na").unwrap();
    assert!(
        !diags
            .iter()
            .any(|d| d["range"]["start"]["character"] == json!(reopened_col)),
        "{diags:?}"
    );
    // The swallowed `)` leaves the extent to the extent rule; the call and its
    // earlier argument survive and count as present.
    let below = lsp.change(&doc, &src.replace("│", "").replace("    lab", "    lab│"));
    let explained = lsp.explain(&below);
    assert_eq!(kind(&explained), "target_key", "{explained}");
    assert!(
        explained["site"]["present_keys"]
            .as_array()
            .unwrap()
            .contains(&json!("driver"))
    );
    assert!(degraded(&explained).contains(&"call_extent_guessed".to_string()));
    assert_eq!(labels(&lsp.completion(&below)), vec!["labels"]);
}

#[test]
fn broken_unterminated_fstring_terminates_and_is_confined_to_its_line() {
    let mut lsp = Lsp::start();
    // Under the harness's receive timeout: a lexer that never ends would fail
    // here rather than stall.
    let doc = lsp.open("BUILD", "x = f\"ex\ntarget(name = \"x\", dri│)\n");
    let clean = lsp.open("clean/BUILD", "x = 1\ntarget(name = \"x\", dri│)\n");
    assert_eq!(lsp.completion(&doc), lsp.completion(&clean));
    let doc = lsp.open("in/BUILD", "target(driver = f\"ex│\n    name = \"x\",\n");
    lsp.completion(&doc);
}

#[test]
fn broken_unclosed_fstring_expression_does_not_swallow_later_lines() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = f\"abc{y\ntarget(name = \"x\", dri│)\n");
    let clean = lsp.open("clean/BUILD", "x = 1\ntarget(name = \"x\", dri│)\n");
    assert_eq!(lsp.completion(&doc), lsp.completion(&clean));
}

#[test]
fn broken_lex_error_on_an_earlier_line_is_confined() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = \"oops\ntarget(dri│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
    assert_eq!(
        degraded_entry(&lsp.explain(&doc), "lex_error_before")["span"],
        json!([4, 9])
    );
}

#[test]
fn broken_stray_char_inside_the_call() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = $, │\n");
    let got = labels(&lsp.completion(&doc));
    assert!(got.contains(&"driver".to_string()), "{got:?}");
    assert!(
        !got.contains(&"name".to_string()),
        "name counted as present: {got:?}"
    );
    let doc = lsp.open("p/BUILD", "target(name = $, dri│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
}

#[test]
fn broken_indentation_error_before_the_cursor() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "if x:\n        a = 1\n    b = 2\n\ty = 3\ntarget(name = \"x\", dri│)\n",
    );
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), vec!["driver"]);
    // Columns unchanged: the edit covers exactly `dri`.
    let item = item(&result, "driver");
    let range = &item["textEdit"]["range"];
    let (s, e) = (
        byte_of(&doc.text, &range["start"]),
        byte_of(&doc.text, &range["end"]),
    );
    assert_eq!(&doc.text[s..e], "dri");
}

#[test]
fn broken_tab_indented_body_still_resolves() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "def f():\n\ttarget(name = \"x\", dri│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
    let doc = lsp.open("def/BUILD", "def f():│\n\ttarget(name = \"x\", dri\n");
    let result = lsp.completion(&doc);
    assert!(heph_items(&result).is_empty(), "stock: {result}");
    assert_eq!(kind(&lsp.explain(&doc)), "none");
}

#[test]
fn broken_open_triple_quote_swallows_the_rest() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = 1\n\"\"\"abc\ntarget(dri│\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "none");
    assert_eq!(reason(&explained).as_deref(), Some("in_lex_error"));
    assert_eq!(explained["reason"]["line"], json!(1), "the opener's line");
    assert!(
        heph_items(&lsp.completion(&doc)).is_empty(),
        "stock passes through"
    );
    lsp.barrier();
    let diags = lsp.last_diagnostics(&doc).unwrap_or_default();
    assert!(
        diags
            .iter()
            .any(|d| d["range"]["start"] == json!({"line": 1, "character": 0})),
        "the diagnostic starts at the opener: {diags:?}"
    );
}

#[test]
fn broken_cursor_above_an_open_triple_quote_answers_in_full() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\", dri│)\n\"\"\"abc\n");
    let clean = lsp.open("clean/BUILD", "target(name = \"x\", dri│)\n");
    assert_eq!(lsp.completion(&doc), lsp.completion(&clean));
}

#[test]
fn broken_mismatched_closer_before_the_cursor() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "foo(]\ntarget(dri│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
}

#[test]
fn broken_mismatched_closer_after_the_cursor_ends_the_key_scan() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "deps = [ target(│ ], name = \"y\")\n");
    let got = labels(&lsp.completion(&doc));
    assert!(
        got.contains(&"name".to_string()),
        "the scan stopped at the ]: {got:?}"
    );
}

#[test]
fn broken_later_statement_does_not_matter() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "target(dri│)\ntarget(name = \"y\", driver = \"ex\n",
    );
    let clean = lsp.open("clean/BUILD", "target(dri│)\n");
    assert_eq!(
        lsp.completion(&doc),
        lsp.completion(&clean),
        "byte-identical"
    );
}

#[test]
fn broken_unclosed_call_ends_at_the_next_column_zero_line() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(│\nname = \"y\"\n");
    assert!(has(&lsp.completion(&doc), "name"));
    assert!(degraded(&lsp.explain(&doc)).contains(&"call_extent_guessed".to_string()));
}

#[test]
fn broken_unclosed_call_inside_a_def_ends_at_its_own_indent() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "def m():\n    target(│\n    other(name = \"y\")\n");
    assert!(has(&lsp.completion(&doc), "name"));
}

#[test]
fn broken_unclosed_call_extent_ignores_column_zero_inside_a_triple_quoted_string() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "target(\n    │\n    labels = \"\"\"\nfoo\n\"\"\",\n",
    );
    let got = labels(&lsp.completion(&doc));
    assert!(
        !got.contains(&"labels".to_string()),
        "labels is present: {got:?}"
    );
    assert!(got.contains(&"driver".to_string()), "{got:?}");
}

#[test]
fn broken_unclosed_call_extent_ignores_a_column_zero_comment() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(\n    │\n# note\n    labels = [\"a\"],\n");
    let got = labels(&lsp.completion(&doc));
    assert!(
        !got.contains(&"labels".to_string()),
        "labels is present: {got:?}"
    );
}

#[test]
fn broken_earlier_unclosed_call_does_not_swallow_a_later_call() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "MY_LOCAL = 1\ntarget(\nx = │\n");
    let result = lsp.completion(&doc);
    assert!(heph_items(&result).is_empty(), "stock, not keys: {result}");
    assert_eq!(kind(&lsp.explain(&doc)), "none");
}

#[test]
fn broken_hover_on_callee_in_unclosed_call() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "tar│get(name = \"x\", driver = \"exec\"\n");
    let text = hover_text(&lsp.hover(&doc));
    assert!(text.contains("cmd") && !text.contains("ldflags"), "{text}");
}

#[test]
fn broken_definition_on_address_without_a_parse() {
    let mut lsp = Lsp::workspace();
    let doc = lsp.open("BUILD", "x = (\ntarget(deps = [\"//lib:u│til\"]\n");
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(lsp.uri("lib/BUILD"), 1)], "the target's line");
}

#[test]
fn broken_unclosed_load_offers_symbols() {
    let mut lsp = Lsp::workspace();
    let doc = lsp.open("BUILD", "load(\"//x:y.star\", \"f│");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["foo", "fun"]);
}

/// `heph.plugin` is defined only inside a plugin module: `heph.│` in a BUILD
/// file offers every plugin, a Starlark one included, but never `plugin`.
#[test]
fn heph_plugin_refused_in_build() {
    let mut lsp = Lsp::with_node_plugin();
    let doc = lsp.open("BUILD", "x = heph.│\n");
    assert_eq!(
        labels(&lsp.completion(&doc)),
        vec!["core", "fs", "node", "types"]
    );
    let doc = lsp.open("a/BUILD", "x = heph.pl│\n");
    assert_eq!(labels(&lsp.completion(&doc)), Vec::<String>::new());
}

/// The `node` plugin's entry with an `Args:` section in its docstring, for
/// signature help's per-parameter docs.
const NODE_ENTRY_WITH_ARGS: &str = "def app(name: str, port: int = 8080):\n    \"\"\"Declare a node app.\n\n    Args:\n        name: The app's name.\n        port: The port it listens on.\n    \"\"\"\n    target(name = name, driver = \"exec\", cmd = \"node\")\n";

/// [`Lsp::with_node_plugin`], its entry [`NODE_ENTRY_WITH_ARGS`].
fn lsp_with_documented_node() -> Lsp {
    let mut lsp = Lsp::with_registry(
        None,
        plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
        hplugin::config::Options::default(),
        |root| {
            let dir = root.join(NODE_PLUGIN_DIR);
            std::fs::create_dir_all(&dir).expect("mkdir plugin");
            std::fs::write(dir.join("functions.star"), NODE_ENTRY_WITH_ARGS).expect("write entry");
            node_registry(root).expect("node parses")
        },
    );
    lsp.initialize();
    lsp
}

/// The one signature in a `textDocument/signatureHelp` answer: its label,
/// the active parameter's label (cut from the label by its offsets), and
/// the answer itself.
fn signature(help: &Value) -> (String, Option<String>, Value) {
    let sig = &help["signatures"][0];
    let label = sig["label"].as_str().expect("a label").to_string();
    let active = help["activeParameter"].as_u64().expect("activeParameter");
    let param = sig["parameters"]
        .get(usize::try_from(active).expect("index"))
        .map(|p| {
            let [s, e] = [&p["label"][0], &p["label"][1]]
                .map(|v| usize::try_from(v.as_u64().expect("offset")).expect("offset"));
            label.get(s..e).expect("offsets in the label").to_string()
        });
    (label, param, sig.clone())
}

/// Signature help inside `heph.<plugin>.<fn>(…)`: a Starlark plugin's
/// function (its parameters' docs from the docstring's `Args:`) and a native
/// one, with the active parameter moving with commas and keywords, the
/// inner call winning, and an unclosed call still answering. Nothing outside
/// a call, nor for a callee the registry does not know.
#[test]
fn signature_help_for_plugin_functions() {
    let mut lsp = lsp_with_documented_node();

    // A Starlark plugin function, right after `(`.
    let doc = lsp.open("BUILD", "heph.node.app(│)\n");
    let (label, param, sig) = signature(&lsp.signature_help(&doc, "("));
    assert!(
        label.starts_with("app(name: str, port: int = 8080) -> "),
        "{label}"
    );
    assert_eq!(param.as_deref(), Some("name: str"));
    let docs = sig["documentation"]["value"].as_str().unwrap_or_default();
    assert!(docs.contains("Declare a node app."), "{docs}");
    assert!(
        !docs.contains("Args:"),
        "the section moved to the parameters: {docs}"
    );
    assert_eq!(
        sig["parameters"][1]["documentation"]["value"],
        json!("The port it listens on.")
    );

    // After a comma: the next positional parameter.
    let doc = lsp.change(&doc, "heph.node.app(\"web\", │)\n");
    assert_eq!(
        signature(&lsp.signature_help(&doc, ",")).1.as_deref(),
        Some("port: int = 8080")
    );

    // After a keyword: that keyword's parameter, wherever it sits.
    let doc = lsp.change(&doc, "heph.node.app(port = 1, name = │)\n");
    assert_eq!(
        signature(&lsp.signature_help(&doc, ",")).1.as_deref(),
        Some("name: str")
    );

    // A native function.
    let doc = lsp.change(&doc, "heph.fs.join(\"a\", │)\n");
    let (label, param, sig) = signature(&lsp.signature_help(&doc, ","));
    assert_eq!(label, "join(a: str, b: str) -> str");
    assert_eq!(param.as_deref(), Some("b: str"));
    assert_eq!(
        sig["documentation"]["value"],
        json!("Join two path segments.")
    );

    // A nested call: the inner call wins; past it, the outer again.
    let doc = lsp.change(&doc, "heph.node.app(name = heph.fs.join(\"a\", │\n");
    let (label, param, _) = signature(&lsp.signature_help(&doc, ","));
    assert!(label.starts_with("join("), "{label}");
    assert_eq!(param.as_deref(), Some("b: str"));
    let doc = lsp.change(&doc, "heph.node.app(name = heph.fs.join(\"a\", \"b\"), │\n");
    assert_eq!(
        signature(&lsp.signature_help(&doc, ",")).1.as_deref(),
        Some("port: int = 8080")
    );

    // A broken document: the call unclosed, an unterminated string after the
    // cursor, another unclosed bracket further down.
    let doc = lsp.change(
        &doc,
        "heph.node.app(\n    \"web\",\n    │ \"unterminated\n\nx = [\n",
    );
    assert_eq!(
        signature(&lsp.signature_help(&doc, ",")).1.as_deref(),
        Some("port: int = 8080")
    );

    // Nothing outside a call, after it closed, for an unknown function, for
    // a plain call, or in a comment.
    for fixture in [
        "x = 1│\n",
        "heph.node.app(\"web\")│\n",
        "heph.node.nope(│)\n",
        "heph.nope.app(│)\n",
        "glob(│)\n",
        "heph.node.app(\"web\", # c│\n)\n",
    ] {
        let doc = lsp.change(&doc, fixture);
        assert_eq!(lsp.signature_help(&doc, "("), Value::Null, "{fixture:?}");
    }

    // `heph/explain` shows what the answer was read from, under `site`.
    let doc = lsp.change(&doc, "heph.node.app(\"web\", port = \"//a:│\")\n");
    let explained = lsp.explain(&doc);
    assert_eq!(kind(&explained), "address", "the site is unchanged");
    assert_eq!(
        explained["site"]["call_arg"],
        json!({"callee": "heph.node.app", "index": 1, "keyword": "port"})
    );
}

/// The server advertises signature help, triggered by `(` and `,`.
#[test]
fn signature_help_is_advertised() {
    let mut lsp = Lsp::new();
    let init = lsp.initialize();
    assert_eq!(
        init["capabilities"]["signatureHelpProvider"],
        json!({"triggerCharacters": ["(", ","], "retriggerCharacters": [","]})
    );
}

/// A Starlark plugin's function answers like a native one: completion and
/// hover from the registry (its annotations and docstring). Its definition
/// is the `def` in the plugin's entry, from the host's record of where each
/// module's file is; a native function has none. Inside the plugin's own
/// module, `//` is the plugin root: a load path completes, and jumps, to the
/// plugin's modules, and a loaded name jumps to its `def` there.
#[test]
fn hosted_function_lsp() {
    let mut lsp = Lsp::with_node_plugin();
    let entry = lsp.uri(&format!("{NODE_PLUGIN_DIR}/functions.star"));
    let util = lsp.uri(&format!("{NODE_PLUGIN_DIR}/lib/util.star"));

    let doc = lsp.open("BUILD", "heph.node.│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["app"]);

    let doc = lsp.open("a/BUILD", "heph.node.a│pp(name = \"web\")\n");
    let hover = hover_text(&lsp.hover(&doc));
    assert!(
        hover.contains("def app(name: str, port: int = 8080)"),
        "{hover}"
    );
    assert!(hover.contains("Declare a node app."), "{hover}");
    assert_eq!(targets(&lsp.definition(&doc)), vec![(entry.clone(), 2)]);

    let doc = lsp.open("b/BUILD", "heph.fs.jo│in(\"a\", \"b\")\n");
    assert_eq!(lsp.definition(&doc), json!([]), "a native function");

    // The plugin's entry, opened in the editor.
    let module = |cursor: &str| NODE_ENTRY.replacen("util.star", cursor, 1);
    let rel = format!("{NODE_PLUGIN_DIR}/functions.star");
    let doc = lsp.open(&rel, &module("util.s│tar"));
    assert_eq!(targets(&lsp.definition(&doc)), vec![(util.clone(), 0)]);
    let doc = lsp.change(
        &doc,
        &NODE_ENTRY.replacen("_label(name)", "_la│bel(name)", 1),
    );
    assert_eq!(targets(&lsp.definition(&doc)), vec![(util.clone(), 0)]);
    let doc = lsp.change(
        &doc,
        &NODE_ENTRY.replacen("\"//src/lib/util.star\"", "\"//│\"", 1),
    );
    assert_eq!(labels(&lsp.completion(&doc)), vec!["//src/lib/util.star"]);
    let doc = lsp.change(&doc, &NODE_ENTRY.replacen("_label = \"label\"", "\"│\"", 1));
    assert_eq!(labels(&lsp.completion(&doc)), vec!["label"]);
    // A load being typed reaches a module the parse never did, in the same
    // asset.
    lsp.write(
        &format!("{NODE_PLUGIN_DIR}/lib/new.star"),
        "def n():\n    pass\n",
    );
    let doc = lsp.change(&doc, &module("ne│w.star"));
    assert_eq!(
        targets(&lsp.definition(&doc)),
        vec![(lsp.uri(&format!("{NODE_PLUGIN_DIR}/lib/new.star")), 0)]
    );
}

/// The `node` plugin's entry with a second function, `api`.
fn node_entry_with_api() -> String {
    format!(
        "{NODE_ENTRY}\ndef api(name: str):\n    \"\"\"Declare an API.\"\"\"\n    target(name = name, driver = \"exec\", cmd = \"api\")\n"
    )
}

/// A `local` plugin's file changing on disk rebuilds the engine, once for a
/// burst of changes, before the next request: completion and hover see the
/// new function. A change elsewhere rebuilds nothing; the root's config
/// file does.
#[test]
fn local_plugin_edit_rebuilds_the_engine() {
    let (mut lsp, builds) = Lsp::with_rebuilt_node_plugin();
    let built = || builds.load(std::sync::atomic::Ordering::SeqCst);
    let doc = lsp.open("BUILD", "heph.node.│\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["app"]);

    lsp.write("lib/BUILD", "# lib\n");
    files_changed(&lsp, &[("lib/BUILD", 2)]);
    assert_eq!(labels(&lsp.completion(&doc)), vec!["app"]);
    assert_eq!(built(), 1, "a BUILD file is no plugin");

    let entry = format!("{NODE_PLUGIN_DIR}/functions.star");
    lsp.write(&entry, &node_entry_with_api());
    files_changed(&lsp, &[(&entry, 2)]);
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": lsp.uri(&format!("{NODE_PLUGIN_DIR}/lib/util.star"))}}),
    );
    assert_eq!(labels(&lsp.completion(&doc)), vec!["api", "app"]);
    assert_eq!(built(), 2, "two changes, one rebuild");

    let doc = lsp.open("a/BUILD", "heph.node.a│pi(name = \"x\")\n");
    let hover = hover_text(&lsp.hover(&doc));
    assert!(hover.contains("def api(name: str)"), "{hover}");
    assert!(hover.contains("Declare an API."), "{hover}");
    assert_eq!(built(), 2, "no change since");

    lsp.write(".hephconfig", "plugins: []\n");
    files_changed(&lsp, &[(".hephconfig", 2)]);
    assert_eq!(labels(&lsp.completion(&doc)), vec!["api", "app"]);
    assert_eq!(built(), 3, "the config file rebuilds");
    assert!(lsp.messages.is_empty(), "{:?}", lsp.messages);
}

/// A rebuild that fails (the plugin no longer parses) keeps the old engine,
/// whose answers keep working, and says so once; the next change that
/// parses is seen.
#[test]
fn local_plugin_that_breaks_keeps_the_old_engine() {
    let (mut lsp, builds) = Lsp::with_rebuilt_node_plugin();
    let built = || builds.load(std::sync::atomic::Ordering::SeqCst);
    let doc = lsp.open("BUILD", "heph.node.│\n");
    let entry = format!("{NODE_PLUGIN_DIR}/functions.star");

    lsp.write(&entry, "def app(:\n");
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": lsp.uri(&entry)}}),
    );
    assert_eq!(labels(&lsp.completion(&doc)), vec!["app"]);
    assert_eq!(built(), 2);
    assert_eq!(lsp.messages.len(), 1, "{:?}", lsp.messages);
    assert_eq!(lsp.messages[0]["type"], json!(1), "an error");
    let message = lsp.messages[0]["message"].as_str().expect("message");
    assert!(
        message.starts_with(
            "heph: rebuilding the engine after a plugin change failed; answers come from the previous one: "
        ),
        "{message}"
    );
    assert!(message.contains("functions.star"), "{message}");

    let app = lsp.open("a/BUILD", "heph.node.a│pp(name = \"x\")\n");
    let hover = hover_text(&lsp.hover(&app));
    assert!(hover.contains("Declare a node app."), "{hover}");
    assert_eq!(built(), 2, "no retry before the next change");
    assert_eq!(lsp.messages.len(), 1, "{:?}", lsp.messages);

    lsp.write(&entry, &node_entry_with_api());
    files_changed(&lsp, &[(&entry, 2)]);
    assert_eq!(labels(&lsp.completion(&doc)), vec!["api", "app"]);
    assert_eq!(built(), 3);
    assert_eq!(lsp.messages.len(), 1, "{:?}", lsp.messages);
}

const NODE_FUNCTIONS: &str = "plugins/node/functions.star";
const NODE_LIB: &str = "plugins/node/lib/util.star";

impl Lsp {
    /// Save `text` as `rel`, a file the editor has not open.
    fn save(&self, rel: &str, text: &str) {
        self.write(rel, text);
        self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": self.uri(rel)}}),
        );
    }

    /// Wait (bounded) for the next diagnostics of `rel`, sending nothing that
    /// could ask the server for them.
    fn next_diagnostics(&mut self, rel: &str) -> Vec<Value> {
        let uri = self.uri(rel);
        loop {
            if let Some(i) = self.diagnostics.iter().position(|p| p["uri"] == json!(uri)) {
                let params = self.diagnostics.remove(i);
                return params["diagnostics"].as_array().expect("array").clone();
            }
            let msg = self.client.receiver.recv_timeout(TIMEOUT);
            self.collect(msg.unwrap_or_else(|e| panic!("no diagnostics of {rel}: {e}")));
        }
    }

    /// The one diagnostic `rel` gets next, as `(line, column, message)`.
    fn next_plugin_error(&mut self, rel: &str) -> (u64, u64, String) {
        let all = self.next_diagnostics(rel);
        let [d] = all.as_slice() else {
            panic!("one diagnostic of {rel}, not {all:?}");
        };
        assert_eq!(d["source"], json!("heph"), "{d}");
        assert_eq!(d["severity"], json!(1), "{d}");
        let at = |k: &str| d["range"]["start"][k].as_u64().expect("position");
        let message = d["message"].as_str().expect("message").to_owned();
        (at("line"), at("character"), message)
    }
}

/// Each way a plugin's code can be broken is shown in the plugin's own file,
/// at its place, with no request asking for it, and cleared once it is
/// mended: in the entry, in a second module, at load and in a top level that
/// fails.
#[test]
fn a_plugins_error_is_shown_in_its_file() {
    let (mut lsp, _builds) = Lsp::with_rebuilt_node_plugin();
    let load = "load(\"//src/lib/util.star\", _label = \"label\")\n";
    for (rel, text, line, column, starts, popup) in [
        (
            NODE_FUNCTIONS,
            "x = 1\ndef app(:\n".to_owned(),
            1,
            8,
            "Parse error: ",
            true,
        ),
        (
            NODE_FUNCTIONS,
            "\nload(\"./no.star\", _a = \"a\")\n".to_owned(),
            1,
            5,
            "load(\"./no.star\"): plugin \"node\" has no file src/no.star",
            true,
        ),
        (
            NODE_FUNCTIONS,
            format!("{load}\ndef app():\n    pass\napp = 1\n"),
            4,
            0,
            "public name \"app\" is bound twice (first at line 3)",
            true,
        ),
        (
            NODE_FUNCTIONS,
            format!("{load}_x = _label(\"é\")\n"),
            1,
            5,
            "\"_label\" is a def of plugin \"node\"; call this inside a def",
            true,
        ),
        (
            NODE_LIB,
            "load(\"../functions.star\", _f = \"app\")\ndef label(n):\n    pass\n".to_owned(),
            0,
            5,
            "load cycle in plugin \"node\": src/functions.star -> src/lib/util.star -> \
             src/functions.star",
            true,
        ),
        (
            NODE_LIB,
            "def label(n)\n".to_owned(),
            0,
            12,
            "Parse error: ",
            true,
        ),
        // The engine builds with this one: only an evaluation finds it.
        (
            NODE_LIB,
            "def label(n):\n    pass\n_e = \"é\" + 1 // 0\n".to_owned(),
            2,
            11,
            "",
            false,
        ),
    ] {
        lsp.messages.clear();
        lsp.save(rel, &text);
        let (l, c, message) = lsp.next_plugin_error(rel);
        assert_eq!((l, c), (line, column), "{text:?}: {message}");
        assert!(
            message.starts_with(&format!("plugin \"node\": {starts}")),
            "{text:?}: {message}"
        );
        assert_eq!(lsp.messages.len(), usize::from(popup), "{text:?}");
        lsp.save(
            rel,
            if rel == NODE_LIB {
                NODE_UTIL
            } else {
                NODE_ENTRY
            },
        );
        assert_eq!(lsp.next_diagnostics(rel), Vec::<Value>::new(), "{text:?}");
    }
}

/// An error that moves to another file leaves the first one, and one in an
/// open document takes the place of what the parse says there, goes with an
/// edit and stays when the document is closed.
#[test]
fn a_plugins_error_follows_the_code() {
    let (mut lsp, _builds) = Lsp::with_rebuilt_node_plugin();
    lsp.save(NODE_LIB, "def label(n)\n");
    lsp.next_plugin_error(NODE_LIB);
    lsp.write(NODE_LIB, NODE_UTIL);
    lsp.save(NODE_FUNCTIONS, "def app(:\n");
    lsp.next_plugin_error(NODE_FUNCTIONS);
    assert_eq!(lsp.next_diagnostics(NODE_LIB), Vec::<Value>::new());

    let doc = lsp.open(NODE_FUNCTIONS, "def app(:│\n");
    let (line, _, message) = lsp.next_plugin_error(NODE_FUNCTIONS);
    assert_eq!(line, 0);
    assert!(
        message.starts_with("plugin \"node\": Parse error"),
        "{message}"
    );
    let doc = lsp.change(&doc, "\n\ndef app():\n    pass│\n");
    assert_eq!(lsp.next_diagnostics(NODE_FUNCTIONS), Vec::<Value>::new());
    lsp.close(&doc);
    lsp.next_plugin_error(NODE_FUNCTIONS);
}

/// A plugin that fails with no place in a file is shown at its entry of the
/// config file, which is found again when it moved; a server that starts so
/// serves on, and is whole once the plugin is mended.
#[test]
fn a_plugin_without_a_place_is_shown_at_its_entry() {
    let config = "plugins:\n  - builtin: buildfile\n  - path: ./plugins/node/plugin.json # ours\n";
    let (mut lsp, builds) =
        Lsp::with_node_files(&[(".hephconfig", config), (NODE_MANIFEST, "bad")]);
    let error = "plugin \"node\": asset \"src\" is missing";
    assert_eq!(
        lsp.next_plugin_error(".hephconfig"),
        (2, 4, error.to_owned())
    );
    assert_eq!(lsp.messages.len(), 1, "{:?}", lsp.messages);
    let said = lsp.messages[0]["message"].as_str().expect("message");
    assert!(
        said.starts_with("heph: building the engine failed; "),
        "{said}"
    );

    // Served, and no error of the missing plugin's own on its calls.
    let doc = lsp.open("BUILD", "heph.node.│app(name = \"x\")\n");
    assert_eq!(lsp.next_diagnostics("BUILD"), Vec::<Value>::new());
    assert_eq!(labels(&lsp.completion(&doc)), Vec::<String>::new());

    lsp.save(".hephconfig", &format!("# moved\n{config}"));
    assert_eq!(
        lsp.next_plugin_error(".hephconfig"),
        (3, 4, error.to_owned())
    );
    lsp.save(
        ".hephconfig",
        "plugins: [{path: ./plugins/node/plugin.json}]\n",
    );
    assert_eq!(
        lsp.next_plugin_error(".hephconfig"),
        (0, 0, error.to_owned())
    );

    lsp.save(NODE_MANIFEST, "good");
    assert_eq!(lsp.next_diagnostics(".hephconfig"), Vec::<Value>::new());
    assert_eq!(labels(&lsp.completion(&doc)), vec!["app"]);
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 4);
}

/// A server that starts with a plugin that does not parse, and with one whose
/// top level fails, shows each in the plugin's file.
#[test]
fn a_plugin_broken_at_start_is_shown() {
    let (mut lsp, _builds) = Lsp::with_node_files(&[(NODE_LIB, "\ndef label(n)\n")]);
    let (line, _, message) = lsp.next_plugin_error(NODE_LIB);
    assert_eq!(line, 1, "{message}");
    lsp.save(NODE_LIB, NODE_UTIL);
    assert_eq!(lsp.next_diagnostics(NODE_LIB), Vec::<Value>::new());

    let fails = "def label(n):\n    pass\n_z = 1 // 0\n";
    let (mut lsp, _builds) = Lsp::with_node_files(&[(NODE_LIB, fails)]);
    let (line, _, message) = lsp.next_plugin_error(NODE_LIB);
    assert_eq!(line, 2, "{message}");
    assert!(lsp.messages.is_empty(), "{:?}", lsp.messages);
}

/// A call that fails inside a plugin is marked in the BUILD file, on the
/// call, naming the plugin, its file and its line; so are one through a macro
/// of the file, one whose plugin does not evaluate, and one that never ends.
/// An error of the BUILD file's own stays unsaid while typing.
#[test]
fn a_call_that_fails_inside_a_plugin_is_marked() {
    let entry = "def app(name):\n    _fail(name)\n\ndef _fail(name):\n    fail(\"no app \" + name)\n\ndef again(n):\n    return again(n + 1)\n\ndef other():\n    heph.other.g()\n";
    let (mut lsp, _builds) = Lsp::with_node_files(&[(NODE_FUNCTIONS, entry)]);
    let at = "plugin \"node\": @node/src/functions.star";
    for (i, (build, line, column, starts)) in [
        (
            "x = 1\ny = heph.node.app(\"é\")│\n",
            1,
            4,
            ":5: fail: no app é",
        ),
        (
            "def m():\n    heph.node.app(\"b\")\n\nm()│\n",
            1,
            4,
            ":5: fail: no app b",
        ),
        (
            "heph.node.again(1)│\n",
            0,
            0,
            ":8: Starlark call stack overflow",
        ),
        (
            "heph.node.other()│\n",
            0,
            0,
            ":11: Object of type `namespace` has no attribute `other`",
        ),
    ]
    .iter()
    .enumerate()
    {
        let rel = format!("p{i}/BUILD");
        lsp.open(&rel, build);
        let (l, c, message) = lsp.next_plugin_error(&rel);
        assert_eq!((l, c), (*line, *column), "{build:?}: {message}");
        assert!(
            message.starts_with(&format!("{at}{starts}")),
            "{build:?}: {message}"
        );
    }
    lsp.open("own/BUILD", "fail(\"mine\")│\n");
    assert_eq!(lsp.next_diagnostics("own/BUILD"), Vec::<Value>::new());

    lsp.save(NODE_FUNCTIONS, "_z = 1 // 0\ndef app(name):\n    pass\n");
    lsp.next_plugin_error(NODE_FUNCTIONS);
    lsp.open("q/BUILD", "heph.node.app(\"a\")│\n");
    let (line, _, message) = lsp.next_plugin_error("q/BUILD");
    assert_eq!(line, 0);
    assert!(message.starts_with(&format!("{at}:1: ")), "{message}");
}

#[test]
fn broken_plugin_namespace_with_broken_tail() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = heph.│\ny = (\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["core", "fs", "types"]);
}

/// A field of literals completes its value to them, quoted the way a driver
/// name is, in every quote state.
#[test]
fn completion_in_a_literal_field_value_offers_its_literals() {
    let mut lsp = Lsp::start();
    let pre = "target(name = \"x\", driver = \"exec\", workdir = ";
    for (i, (value, after)) in [
        ("\"│\")", "\"tree_root\")"),
        ("\"tree_r│\")", "\"tree_root\")"),
        ("'tr│')", "'tree_root')"),
        ("\"tr│)", "\"tree_root\")"),
    ]
    .iter()
    .enumerate()
    {
        let fixture = format!("{pre}{value}\n");
        let doc = lsp.open(&format!("e{i}/BUILD"), &fixture);
        assert_eq!(kind(&lsp.explain(&doc)), "field_value", "{fixture:?}");
        let result = lsp.completion(&doc);
        assert!(has(&result, "tree_root"), "{fixture:?}: {result}");
        assert_eq!(
            apply(&doc.text, &item(&result, "tree_root")),
            format!("{pre}{after}\n"),
            "{fixture:?}"
        );
    }

    // Every literal, and nothing else, in the empty string.
    let doc = lsp.open("s/BUILD", &format!("{pre}\"│\")\n"));
    assert_eq!(
        labels(&lsp.completion(&doc)),
        ["caller", "tree_package", "tree_root"]
    );
}

/// Where heph has no literal to offer, a field's string answers as `none`
/// did: a field with no literals, an unknown driver, a prefix no literal starts with.
/// Before a string the position is not a site at all (a variable may stand
/// there), a value inside a nested bracket is not the field's, and an address
/// keeps its own site.
#[test]
fn a_field_value_without_literals_passes_the_stock_answer_through() {
    let mut lsp = Lsp::start();
    for (i, fixture) in [
        "target(name = \"x\", driver = \"exec\", cmd = \"tr│\")\n",
        "target(name = \"x\", driver = \"nope\", workdir = \"tr│\")\n",
        "target(name = \"x\", driver = \"exec\", workdir = \"root│\")\n",
    ]
    .iter()
    .enumerate()
    {
        let doc = lsp.open(&format!("p{i}/BUILD"), fixture);
        assert_eq!(kind(&lsp.explain(&doc)), "field_value", "{fixture:?}");
        let result = lsp.completion(&doc);
        assert!(heph_items(&result).is_empty(), "{fixture:?}: {result}");
    }
    let doc = lsp.open(
        "i/BUILD",
        "MY_WD = 1\ntarget(name = \"x\", driver = \"exec\", workdir = MY_│)\n",
    );
    assert_eq!(kind(&lsp.explain(&doc)), "none");
    assert!(has(&lsp.completion(&doc), "MY_WD"));
    // Nested in a list: not the field's value.
    let doc = lsp.open(
        "n/BUILD",
        "target(name = \"x\", driver = \"exec\", workdir = [\"tr│\"])\n",
    );
    assert_ne!(kind(&lsp.explain(&doc)), "field_value");
    // An address-shaped string stays an address.
    let doc = lsp.open(
        "a/BUILD",
        "target(name = \"x\", driver = \"exec\", deps = \"//li│\")\n",
    );
    assert_eq!(kind(&lsp.explain(&doc)), "address");
}

/// A `provider_state(` field's string completes from the provider's schema,
/// through a `bool | "…" | …` union, never offering a literal that cannot be
/// typed between quotes (`""`, one holding a quote or a control character).
/// An unknown provider passes the stock answer through.
#[test]
fn completion_in_a_provider_state_literal_field_offers_its_literals() {
    let mut lsp = Lsp::start();
    let pre = "provider_state(provider = \"go\", buildmode = ";
    let doc = lsp.open("BUILD", &format!("{pre}\"│\")\n"));
    assert_eq!(kind(&lsp.explain(&doc)), "field_value");
    assert_eq!(labels(&lsp.completion(&doc)), ["default", "pie"]);

    let doc = lsp.open("p/BUILD", &format!("{pre}\"p│\")\n"));
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), ["pie"]);
    assert_eq!(
        apply(&doc.text, &item(&result, "pie")),
        format!("{pre}\"pie\")\n")
    );
    // Only unofferable literals start with `s` / `t`: stock.
    for (i, prefix) in ["s", "t"].iter().enumerate() {
        let doc = lsp.open(&format!("s{i}/BUILD"), &format!("{pre}\"{prefix}│\")\n"));
        assert!(heph_items(&lsp.completion(&doc)).is_empty(), "{prefix}");
    }

    let doc = lsp.open(
        "u/BUILD",
        "provider_state(provider = \"nope\", buildmode = \"p│\")\n",
    );
    assert_eq!(kind(&lsp.explain(&doc)), "field_value");
    assert!(heph_items(&lsp.completion(&doc)).is_empty());
}

/// Corner rows of a field's string: non-ASCII or an escape before the cursor
/// (no panic, nothing offered, since no literal starts with that text), and a
/// cursor in the middle of a closed literal (the edit replaces the whole
/// content).
#[test]
fn completion_in_a_field_value_corner_cases() {
    let mut lsp = Lsp::start();
    let pre = "target(name = \"x\", driver = \"exec\", workdir = ";
    for (i, value) in ["\"é│\")", "\"tree\\x5f│\")"].iter().enumerate() {
        let doc = lsp.open(&format!("c{i}/BUILD"), &format!("{pre}{value}\n"));
        let result = lsp.completion(&doc);
        assert!(result.is_array(), "{value}: {result}");
        assert!(heph_items(&result).is_empty(), "{value}: {result}");
    }

    let doc = lsp.open("m/BUILD", &format!("{pre}\"tree_│root\")\n"));
    assert_eq!(kind(&lsp.explain(&doc)), "field_value");
    let result = lsp.completion(&doc);
    assert_eq!(labels(&result), ["tree_package", "tree_root"]);
    assert_eq!(
        apply(&doc.text, &item(&result, "tree_root")),
        format!("{pre}\"tree_root\")\n")
    );
    assert_eq!(
        apply(&doc.text, &item(&result, "tree_package")),
        format!("{pre}\"tree_package\")\n")
    );
}

#[test]
fn completion_in_driver_value_without_a_string_inserts_quotes() {
    let mut lsp = Lsp::start();
    for (i, (fixture, after)) in [
        (
            "target(name = \"x\", driver = │)\n",
            "target(name = \"x\", driver = \"exec\")\n",
        ),
        (
            "target(name = \"x\", driver = ex│)\n",
            "target(name = \"x\", driver = \"exec\")\n",
        ),
        (
            "target(name = \"x\", driver = \"│\")\n",
            "target(name = \"x\", driver = \"exec\")\n",
        ),
    ]
    .iter()
    .enumerate()
    {
        let doc = lsp.open(&format!("q{i}/BUILD"), fixture);
        let result = lsp.completion(&doc);
        assert!(has(&result, "exec"), "{fixture:?}: {result}");
        assert_eq!(
            apply(&doc.text, &item(&result, "exec")),
            *after,
            "{fixture:?}"
        );
    }
    let doc = lsp.open("q/BUILD", "provider_state(provider = │)\n");
    let result = lsp.completion(&doc);
    assert_eq!(
        apply(&doc.text, &item(&result, "go")),
        "provider_state(provider = \"go\")\n"
    );
}

#[test]
fn broken_shadowing_survives_edits_above_the_call() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "def target(**kw):\n    pass\n\ntarget(│)\n");
    assert!(heph_items(&lsp.completion(&doc)).is_empty());
    let doc = lsp.change(&doc, "x = (\ndef target(**kw):\n    pass\n\ntarget(│)\n");
    assert!(
        heph_items(&lsp.completion(&doc)).is_empty(),
        "still no heph schema"
    );
    let explained = lsp.explain(&doc);
    assert_eq!(reason(&explained).as_deref(), Some("callee_rebound"));
    assert_eq!(degraded_entry(&explained, "ast_stale")["behind"], json!(1));
}

#[test]
fn broken_document_publishes_diagnostics_and_still_completes() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \"x\")\n");
    let doc = lsp.change(&doc, "target(name = \"x\", dri│");
    let result = lsp.completion(&doc);
    assert_eq!(
        labels(&result),
        vec!["driver"],
        "the same version answers in full"
    );
    let published = lsp
        .diagnostics
        .iter()
        .rev()
        .find(|d| d["uri"] == json!(doc.uri) && d["version"] == json!(doc.version))
        .expect("diagnostics for the broken version");
    assert!(
        !published["diagnostics"].as_array().unwrap().is_empty(),
        "{published}"
    );
}

#[test]
fn completion_after_three_rapid_didchanges_uses_the_latest_text() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = 1\n");
    let doc = lsp.change(&doc, "target(│");
    let doc = lsp.change(&doc, "provider_state(│");
    let doc = lsp.change(&doc, "target(name = \"x\", dri│)\n");
    assert_eq!(labels(&lsp.completion(&doc)), vec!["driver"]);
}

#[test]
fn broken_unclosed_call_in_def_ends_at_own_indent() {
    let mut lsp = Lsp::start();
    let doc = lsp.open(
        "BUILD",
        "def m():\n    target(│\n    target(name = \"y\", driver = \"exec\")\n",
    );
    let got = labels(&lsp.completion(&doc));
    assert!(got.contains(&"driver".to_string()), "{got:?}");
    assert!(
        got.contains(&"name".to_string()),
        "the second call's keys: {got:?}"
    );
    assert!(!got.contains(&"cmd".to_string()), "nor its driver: {got:?}");
}

// ---------------------------------------------------------------------------
// The sweeps over every fixture.
// ---------------------------------------------------------------------------

/// The four broken variants of a fixture (marker kept).
fn variants(fixture: &str, skip_c: bool) -> Vec<(&'static str, String)> {
    let at = fixture.find(CURSOR).expect("cursor marker");
    let before = &fixture[..at + CURSOR.len_utf8()];
    let mut out = vec![
        ("a", before.to_string()),
        ("b", format!("{before}\nz = \"oops\n)))\n")),
    ];
    if !skip_c {
        // A line holding an unterminated string and an astral character,
        // above the statement enclosing the cursor.
        let mut start = fixture[..at].rfind('\n').map_or(0, |i| i + 1);
        while start > 0
            && fixture[start..]
                .chars()
                .next()
                .is_some_and(|c| c == ' ' || c == '\t' || c == '\n' || c == ')')
        {
            start = fixture[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        }
        out.push((
            "c",
            format!("{}z = \"oops 😀\n{}", &fixture[..start], &fixture[start..]),
        ));
    }
    let mut crlf = String::new();
    let mut prev = '\0';
    for c in fixture.chars() {
        if c == '\n' && prev != '\r' {
            crlf.push('\r');
        }
        crlf.push(c);
        prev = c;
    }
    out.push(("d", crlf));
    out
}

#[test]
fn site_is_a_function_of_the_prefix() {
    let mut lsp = Lsp::workspace();
    for (n, (name, fixture, skip_c)) in FIXTURES.iter().enumerate() {
        // Hover-only sites read the `(` after the cursor by definition.
        if name.starts_with("callee") {
            continue;
        }
        // Labels are heph's: where the stock answer passes through it depends
        // on the last good parse, which a broken variant does not have.
        let heph_labels = |result: &Value| -> Vec<String> {
            heph_items(result)
                .iter()
                .filter_map(|i| i["label"].as_str().map(str::to_string))
                .collect()
        };
        let doc = lsp.open(&format!("o{n}/BUILD"), fixture);
        let original = lsp.explain(&doc);
        let original_labels = heph_labels(&lsp.completion(&doc));
        let in_call = !original["site"]["call"].is_null();
        let key_site = matches!(
            kind(&original).as_str(),
            "target_key" | "state_key" | "arg_key"
        );
        for (v, text) in variants(fixture, *skip_c) {
            // Opened fresh, and reached by didChange from the original (only
            // the second has a stale AST to exercise).
            let fresh = lsp.open(&format!("v{n}{v}/BUILD"), &text);
            let edited_base = lsp.open(&format!("e{n}{v}/BUILD"), fixture);
            let edited = lsp.change(&edited_base, &text);
            for (how, d) in [("fresh", &fresh), ("didChange", &edited)] {
                let explained = lsp.explain(d);
                assert_eq!(
                    fields(&explained),
                    fields(&original),
                    "{name} ({v}, {how}): {text:?}\n{explained}\n{original}"
                );
                let got = heph_labels(&lsp.completion(d));
                let check_equal = matches!(v, "c" | "d") || (v == "b" && !in_call);
                if check_equal {
                    assert_eq!(got, original_labels, "{name} ({v}, {how}) labels");
                } else if v == "a" && key_site {
                    for l in &original_labels {
                        assert!(got.contains(l), "{name} (a, {how}): {l} lost: {got:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn text_edit_never_removes_bytes_outside_the_token() {
    let mut lsp = Lsp::workspace();
    for (n, (name, fixture, _)) in FIXTURES.iter().enumerate() {
        let doc = lsp.open(&format!("t{n}/BUILD"), fixture);
        let explained = lsp.explain(&doc);
        let Some(token) = explained["site"]["token"].as_array() else {
            continue;
        };
        let (ts, te) = (
            token[0].as_u64().unwrap() as usize,
            token[1].as_u64().unwrap() as usize,
        );
        for item in heph_items(&lsp.completion(&doc)) {
            let range = &item["textEdit"]["range"];
            let (s, e) = (
                byte_of(&doc.text, &range["start"]),
                byte_of(&doc.text, &range["end"]),
            );
            assert!(
                ts <= s && e <= te,
                "{name}: edit {s}..{e} outside the token {ts}..{te}: {item}"
            );
            // And applying it changes no byte outside the token.
            let applied = apply(&doc.text, &item);
            assert!(applied.starts_with(&doc.text[..ts]), "{name}: {item}");
            assert!(applied.ends_with(&doc.text[te..]), "{name}: {item}");
        }
    }
}

// ---------------------------------------------------------------------------
// The owned loop: lifecycle, document lifetime, URIs, position encoding.
// ---------------------------------------------------------------------------

/// JSON-RPC / LSP error codes the loop answers with.
const SERVER_NOT_INITIALIZED: i32 = -32002;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;

#[test]
fn lifecycle_initialize_shutdown_exit_returns() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(│)\n");
    assert!(has(&lsp.completion(&doc), "name"));
    lsp.shutdown_and_exit()
        .expect("the loop returns cleanly after shutdown and exit");
}

#[test]
fn request_before_initialize_is_rejected() {
    let mut lsp = Lsp::new();
    let uri = lsp.uri("BUILD");
    let code = lsp.error_code(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(code, Some(SERVER_NOT_INITIALIZED));
    // The handshake still works afterwards.
    lsp.initialize();
    let doc = lsp.open("BUILD", "target(│)\n");
    assert!(has(&lsp.completion(&doc), "name"));
}

#[test]
fn request_after_shutdown_is_rejected() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(│)\n");
    let resp = lsp.request_raw("shutdown", Value::Null);
    assert!(resp.response_result.is_ok(), "{resp:?}");
    let params = lsp.at(&doc);
    assert_eq!(
        lsp.error_code("textDocument/completion", params),
        Some(INVALID_REQUEST)
    );
    lsp.notify("exit", Value::Null);
    lsp.join().expect("exit after shutdown returns cleanly");
}

#[test]
fn cancel_request_is_acknowledged() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(│)\n");
    // Every request is answered before the next message is read, so a
    // cancellation names a request that is already done: it changes nothing
    // and the loop carries on.
    lsp.notify("$/cancelRequest", json!({"id": lsp.next_id}));
    lsp.notify("$/cancelRequest", json!({"id": 9999}));
    assert!(has(&lsp.completion(&doc), "name"));
}

#[test]
fn unknown_method_is_an_error() {
    let mut lsp = Lsp::start();
    assert_eq!(
        lsp.error_code("workspace/symbol", json!({"query": "x"})),
        Some(METHOD_NOT_FOUND)
    );
    // An unknown notification is ignored, and the loop keeps serving.
    lsp.notify("heph/unknownNotification", json!({}));
    let doc = lsp.open("BUILD", "target(│)\n");
    assert!(has(&lsp.completion(&doc), "name"));
}

#[test]
fn did_close_frees_the_document_model() {
    let mut lsp = Lsp::start();
    let a = lsp.open("a/BUILD", "target(name = \"a\")\n");
    let b = lsp.open("b/BUILD", "target(name = \"b\")\n");
    let counts = |lsp: &mut Lsp| lsp.request("heph/documents", Value::Null);
    assert_eq!(
        counts(&mut lsp),
        json!({"documents": 2, "parses": 2, "indexes": 2})
    );
    lsp.close(&a);
    assert_eq!(
        counts(&mut lsp),
        json!({"documents": 1, "parses": 1, "indexes": 1})
    );
    lsp.close(&b);
    assert_eq!(
        counts(&mut lsp),
        json!({"documents": 0, "parses": 0, "indexes": 0})
    );
}

#[test]
fn request_after_did_close_is_stock() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(│)\n");
    assert!(has(&lsp.completion(&doc), "name"));
    lsp.close(&doc);
    let result = lsp.completion(&doc);
    assert!(
        !has(&result, "name"),
        "a closed document gets no heph answer: {result}"
    );
    assert!(lsp.hover(&doc).is_null());
}

#[test]
fn uri_with_spaces_and_non_ascii_round_trips() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("a dir/café/BUILD", "NAME = \"x\"\n\ntarget(name = NA│ME)\n");
    assert!(doc.uri.contains("a%20dir/caf%C3%A9/BUILD"), "{}", doc.uri);
    // The definition comes back on the same URI the client sent.
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(doc.uri.clone(), 0)]);
    // So do the diagnostics.
    let broken = lsp.open("a dir/café/x.BUILD", "broken(\n");
    lsp.barrier();
    assert!(
        lsp.last_diagnostics(&broken).is_some_and(|d| !d.is_empty()),
        "the parse error is published on the client's URI: {:?}",
        lsp.diagnostics
    );
}

#[test]
fn position_encoding_negotiates_utf8_utf16_utf32() {
    // The column of `dri│` follows a non-ASCII name, so each encoding counts
    // it differently; the answer must be the same in all three.
    let fixture = "target(name = \"café😀\", dri│)\n";
    for (offered, chosen) in [
        (json!(["utf-8", "utf-16"]), "utf-8"),
        (json!(["utf-16"]), "utf-16"),
        (json!(["utf-32"]), "utf-32"),
        (json!(["latin-1"]), "utf-16"),
        (json!([]), "utf-16"),
    ] {
        let mut lsp = Lsp::new();
        let result = lsp.initialize_with(json!({"general": {"positionEncodings": offered}}));
        assert_eq!(
            result["capabilities"]["positionEncoding"],
            json!(chosen),
            "offered {offered}"
        );
        let doc = lsp.open("BUILD", fixture);
        let result = lsp.completion(&doc);
        assert_eq!(labels(&result), vec!["driver"], "{chosen}: {result}");
        // The edit comes back in the same encoding: it starts where `dri`
        // does.
        let start = &item(&result, "driver")["textEdit"]["range"]["start"];
        assert_eq!(
            start["character"].as_u64(),
            Some(u64::from(doc.character) - 3),
            "{chosen}"
        );
    }
    // No `general` capabilities at all: fails closed to UTF-16.
    let mut lsp = Lsp::new();
    let result = lsp.initialize();
    assert_eq!(result["capabilities"]["positionEncoding"], json!("utf-16"));
}

// ---------------------------------------------------------------------------
// Vendored parity: what the stock server did, the vendored modules keep doing,
// except where the vendored crate's NOTICE lists a fix.
// ---------------------------------------------------------------------------

#[test]
fn parity_local_symbol_goto() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "NAME = \"x\"\n\ntarget(name = NA│ME)\n");
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found, vec![(doc.uri.clone(), 0)], "the assignment line");
}

#[test]
fn parity_loaded_file_goto() {
    let mut lsp = Lsp::start();
    lsp.write("lib/BUILD", "def make_name(s):\n    return s\n");
    let doc = lsp.open("BUILD", "load(\"//l│ib\", \"make_name\")\n");
    let found = targets(&lsp.definition(&doc));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].0.ends_with("/lib/BUILD"),
        "the loaded file: {found:?}"
    );
}

#[test]
fn parity_diagnostics_published_and_cleared_on_close() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "target(name = \n");
    lsp.barrier();
    let published = lsp.last_diagnostics(&doc).expect("diagnostics published");
    assert!(!published.is_empty(), "the parse error is published");
    lsp.close(&doc);
    lsp.barrier();
    let cleared = lsp
        .last_diagnostics(&doc)
        .expect("diagnostics re-published");
    assert!(cleared.is_empty(), "closing clears them: {cleared:?}");
}

/// The heph diagnostics for `text`, opened as a BUILD file in a server whose
/// workspace sets `requireTypeAnnotations` to `on`.
fn annotation_diagnostics(on: bool, text: &str) -> Vec<Value> {
    let mut opts = hplugin::config::Options::default();
    opts.insert(
        "requireTypeAnnotations".to_string(),
        serde_yaml::Value::Bool(on),
    );
    let mut lsp = Lsp::with_buildfile(
        None,
        plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
        opts,
    );
    lsp.initialize();
    let doc = lsp.open("pkg/BUILD", text);
    lsp.barrier();
    lsp.last_diagnostics(&doc)
        .expect("diagnostics published")
        .into_iter()
        .filter(|d| d["source"] == json!("heph"))
        .collect()
}

#[test]
fn require_annotations_diagnostic() {
    // One untyped parameter, one typed; a type error in a def body; and a
    // call the document cannot evaluate (an unknown name), so the marks come
    // from the parse alone.
    let text = "def make(name, count: int):\n    \
                x: str = 1\n    \
                return undefined_fn(name)\n\n\
                def wrap(*args, **kwargs):\n    pass\n";
    let on = annotation_diagnostics(true, text);
    let marks: Vec<(String, Value)> = on
        .iter()
        .map(|d| {
            (
                d["message"].as_str().unwrap_or("").to_string(),
                d["range"].clone(),
            )
        })
        .collect();
    assert_eq!(
        marks,
        [
            (
                "parameter `name` of `make` has no type; add `: <type>`".to_string(),
                json!({"start": {"line": 0, "character": 9}, "end": {"line": 0, "character": 13}}),
            ),
            (
                "parameter `*args` of `wrap` has no type; add `: <type>`".to_string(),
                json!({"start": {"line": 4, "character": 9}, "end": {"line": 4, "character": 14}}),
            ),
            (
                "parameter `**kwargs` of `wrap` has no type; add `: <type>`".to_string(),
                json!({"start": {"line": 4, "character": 16}, "end": {"line": 4, "character": 24}}),
            ),
        ],
        "each missing annotation, at its parameter, and never the type error (E3)"
    );
    assert!(
        annotation_diagnostics(false, text).is_empty(),
        "nothing when the option is off"
    );
}

#[test]
fn require_annotations_exempts_a_literal_default() {
    // `n = 1` is typed by its default; `o = None` is not.
    let on = annotation_diagnostics(true, "def f(n = 1, o = None):\n    pass\n");
    let marks: Vec<(&str, &Value)> = on
        .iter()
        .map(|d| (d["message"].as_str().unwrap_or(""), &d["range"]["start"]))
        .collect();
    assert_eq!(
        marks,
        [(
            "parameter `o` of `f` has no type; add `: <type>`",
            &json!({"line": 0, "character": 13}),
        )],
        "a mark on `o` only"
    );
}

#[test]
fn require_annotations_marks_a_container_default() {
    // A container display types its parameter as a container of `Any`, which
    // the rule does not accept: the mark says so, as `build-lint-check` does.
    let on = annotation_diagnostics(true, "def f(n = 1, srcs = [], deps = []):\n    pass\n");
    let marks: Vec<(&str, &Value)> = on
        .iter()
        .map(|d| (d["message"].as_str().unwrap_or(""), &d["range"]["start"]))
        .collect();
    assert_eq!(
        marks,
        [
            (
                "parameter `srcs` of `f` is typed `list` by its default, a list of `Any`; \
                 add a type with no `Any`, e.g. `: list[str]`",
                &json!({"line": 0, "character": 13}),
            ),
            (
                "parameter `deps` of `f` is typed `list` by its default, a list of `Any`; \
                 add `: heph.types.Deps`",
                &json!({"line": 0, "character": 24}),
            ),
        ],
        "a mark on each container default, none on `n`"
    );
}

#[test]
fn parity_builtin_hover() {
    let mut lsp = Lsp::start();
    let doc = lsp.open("BUILD", "x = l│en([1])\n");
    let text = hover_text(&lsp.hover(&doc));
    assert!(text.contains("len"), "the builtin's doc: {text}");
}

#[test]
fn parity_string_completion() {
    let mut lsp = Lsp::start();
    lsp.write("lib/BUILD", "def make_name(s):\n    return s\n");
    let doc = lsp.open("BUILD", "load(\"//│\", \"make_name\")\n");
    let result = lsp.completion(&doc);
    assert!(has(&result, "//lib"), "package paths complete: {result}");
}

// ---------------------------------------------------------------------------
// One workspace: the folder the editor sends, inside the bound repo.
// ---------------------------------------------------------------------------

const INVALID_PARAMS: i32 = -32602;

#[test]
fn initialize_warns_on_more_than_one_workspace_folder() {
    let mut lsp = Lsp::new();
    let other = tempfile::tempdir().expect("tempdir");
    let root = lsp.root();
    lsp.request(
        "initialize",
        json!({
            "processId": null,
            "workspaceFolders": [
                {"uri": file_uri(&root), "name": "first"},
                {"uri": file_uri(other.path()), "name": "second"},
            ],
            "capabilities": {},
        }),
    );
    lsp.barrier();
    assert_eq!(lsp.messages.len(), 1, "{:?}", lsp.messages);
    assert_eq!(lsp.messages[0]["type"], json!(2), "a warning");
    // Only the first is used, and it serves.
    let doc = lsp.open("BUILD", "target(│)\n");
    assert!(has(&lsp.completion(&doc), "name"));
}

#[test]
fn initialize_refuses_a_folder_outside_the_repo() {
    let mut lsp = Lsp::new();
    let other = tempfile::tempdir().expect("tempdir");
    let code = lsp.error_code(
        "initialize",
        json!({
            "processId": null,
            "workspaceFolders": [{"uri": file_uri(other.path()), "name": "elsewhere"}],
            "capabilities": {},
        }),
    );
    assert_eq!(code, Some(INVALID_PARAMS));
}

#[test]
fn document_outside_the_root_gets_stock_with_a_reason() {
    let mut lsp = Lsp::start();
    let other = tempfile::tempdir().expect("tempdir");
    let path = other
        .path()
        .canonicalize()
        .expect("canonical")
        .join("BUILD");
    std::fs::write(&path, "target()\n").expect("write");
    let uri = file_uri(&path);
    lsp.notify(
        "textDocument/didOpen",
        json!({"textDocument": {
            "uri": uri, "languageId": "starlark", "version": 1, "text": "target()\n",
        }}),
    );
    let doc = Doc {
        uri,
        text: "target()\n".to_string(),
        line: 0,
        character: 7,
        version: 1,
    };
    assert_eq!(reason(&lsp.explain(&doc)).as_deref(), Some("outside_root"));
    assert!(heph_items(&lsp.completion(&doc)).is_empty());
}

// ---------------------------------------------------------------------------
// `heph/packageTargets`: a package's targets, for an editor extension.
// ---------------------------------------------------------------------------

const REQUEST_FAILED: i32 = -32803;

/// A folder whose package has no BUILD file: another provider's targets.
#[test]
fn package_targets_of_a_folder_with_no_build_file() {
    let mut lsp = Lsp::start();
    lsp.listed.add("gen/x", &["b", "a"]);
    std::fs::create_dir_all(lsp.root().join("gen/x")).expect("mkdir");
    let uri = lsp.uri("gen/x");
    assert_eq!(
        lsp.request("heph/packageTargets", json!({"uri": uri})),
        json!({
            "package": "gen/x",
            "targets": ["//gen/x:a", "//gen/x:b"],
            "rows": [
                {"addr": "//gen/x:a", "title": "a", "doc": null},
                {"addr": "//gen/x:b", "title": "b", "doc": null},
            ],
        })
    );
}

/// Each row carries its target's title and doc body, from the one listing
/// the addresses came from. A one-line doc has no body, a doc whose first
/// line is a bare heading marker is titled by the target's name, and a meta
/// with no doc reads as no meta.
#[test]
fn package_targets_carries_each_title_and_doc() {
    let mut lsp = Lsp::start();
    lsp.listed
        .add("gen/x", &["full", "marker", "one_line", "params_only"]);
    let no_doc = TargetMeta::check(&MetaDecl {
        params: vec![("p".to_string(), Some("v".to_string()))],
        ..MetaDecl::default()
    })
    .expect("a valid meta")
    .meta
    .expect("a declared meta");
    for (name, meta) in [
        ("full", meta("Seed the db\n\nTakes a minute.\nTwice.", &[])),
        ("marker", meta("#\nOnly a body.", &[])),
        ("one_line", meta("Run it", &[])),
        ("params_only", Arc::new(no_doc)),
    ] {
        lsp.attached.set_meta("gen/x", name, meta);
    }
    std::fs::create_dir_all(lsp.root().join("gen/x")).expect("mkdir");
    let uri = lsp.uri("gen/x");
    let result = lsp.request("heph/packageTargets", json!({"uri": uri}));
    assert_eq!(
        result["rows"],
        json!([
            {"addr": "//gen/x:full", "title": "Seed the db", "doc": "Takes a minute.\nTwice."},
            {"addr": "//gen/x:marker", "title": "marker", "doc": "Only a body."},
            {"addr": "//gen/x:one_line", "title": "Run it", "doc": null},
            {"addr": "//gen/x:params_only", "title": "params_only", "doc": null},
        ])
    );
    assert_eq!(lsp.listed.target_calls(), 1, "one listing answers it all");
}

/// A file names its directory's package: the BUILD file's targets and every
/// other provider's.
#[test]
fn package_targets_of_a_file_in_a_build_package() {
    let mut lsp = Lsp::start();
    lsp.listed.add("app", &["gen"]);
    lsp.write("app/BUILD", APP_BUILD);
    lsp.write("app/notes.txt", "");
    let uri = lsp.uri("app/notes.txt");
    assert_eq!(
        lsp.request("heph/packageTargets", json!({"uri": uri})),
        json!({
            "package": "app",
            "targets": ["//app:gen", "//app:x"],
            "rows": [
                {"addr": "//app:gen", "title": "gen", "doc": null},
                {"addr": "//app:x", "title": "x", "doc": null},
            ],
        })
    );
}

/// A URI that names no package under the root is the caller's mistake, and
/// the message says which.
#[test]
fn package_targets_refuses_a_uri_that_names_no_package() {
    let mut lsp = Lsp::start();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let outside = file_uri(&elsewhere.path().canonicalize().expect("canonical"));
    let missing = lsp.uri("no/such/dir");
    for (uri, says) in [
        (outside, "outside the heph root"),
        ("untitled:Untitled-1".to_string(), "not a local `file:` URI"),
        (missing, "cannot be read"),
    ] {
        let err = lsp
            .request_raw("heph/packageTargets", json!({"uri": uri}))
            .response_result
            .expect_err(&uri);
        assert_eq!(err.code, INVALID_PARAMS, "{uri}: {err:?}");
        assert!(err.message.contains(says), "{uri}: {}", err.message);
    }
}

/// A listing that fails is an error, never an empty list: an empty list
/// means the package has no targets.
#[test]
fn package_targets_reports_a_failed_listing() {
    let mut lsp = Lsp::start();
    lsp.listed
        .failing
        .lock()
        .expect("listed lock")
        .push("app".to_string());
    lsp.write("app/BUILD", APP_BUILD);
    let uri = lsp.uri("app");
    let err = lsp
        .request_raw("heph/packageTargets", json!({"uri": uri}))
        .response_result
        .expect_err("a failed listing");
    assert_eq!(err.code, REQUEST_FAILED, "{err:?}");
    assert!(
        err.message.contains("provider `go` failed to list //app"),
        "{}",
        err.message
    );
}

/// The request's `workDoneToken` carries the listing's progress.
#[test]
fn package_targets_reports_progress_on_the_request_token() {
    let mut lsp = Lsp::start();
    lsp.write("app/BUILD", APP_BUILD);
    let uri = lsp.uri("app");
    let result = lsp.request(
        "heph/packageTargets",
        json!({"uri": uri, "workDoneToken": "tok-2"}),
    );
    assert_eq!(result["targets"], json!(["//app:x"]));
    assert_eq!(progress_kinds(&lsp), begin_end(json!("tok-2")));
}

// ---------------------------------------------------------------------------
// Sessions in the editor (docs/LSP.md, "Sessions").
// ---------------------------------------------------------------------------

use plugin_buildfile::pluginbuildfile::{
    LspManualTimer, LspSession, LspSessionCounts, LspSessionStat, LspSessionTimer, LspSessions,
    LspWorkspaceRoot, SessionFileStamp,
};

/// What the fake's `snapshot` answers for one session.
#[derive(Clone)]
enum FakeRead {
    Ok(LspSession),
    /// `snapshot` fails, as a torn `status.json` read by a source that errs.
    Err,
    /// `snapshot` finds nothing: the directory was removed after the stat.
    Gone,
}

#[derive(Default)]
struct FakeState {
    /// Each session's read and file stamp.
    sessions: std::collections::BTreeMap<String, (FakeRead, u64)>,
    rows: Vec<Value>,
    stats: usize,
    snapshots: std::collections::HashMap<String, usize>,
    /// The next `stat` panics, killing the poller thread.
    panic_on_stat: bool,
    /// `stat` fails while this is set, as a listing out of descriptors does.
    fail_stat: bool,
    /// `stat` blocks until this is cleared, as a stat on a hung mount does.
    stuck: bool,
    /// A `stat` is blocked on `stuck`, or sleeping out `stat_delay`.
    stuck_in_stat: bool,
    /// Every `stat` takes this long, as a stat on a slow mount does.
    stat_delay: Option<Duration>,
}

/// What a buggy session reader does: the poller thread dies.
fn reader_panics() -> ! {
    panic!("the session reader panicked")
}

/// An [`LspSessions`] held in memory, counting every read.
#[derive(Default)]
struct FakeSessions {
    state: Mutex<FakeState>,
    polled: Condvar,
}

impl std::fmt::Debug for FakeSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeSessions")
    }
}

impl LspSessions for FakeSessions {
    fn list(&self, _workspace: &LspWorkspaceRoot) -> anyhow::Result<Vec<Value>> {
        Ok(self.state.lock().expect("fake lock").rows.clone())
    }

    fn stat(&self) -> anyhow::Result<Vec<LspSessionStat>> {
        let mut s = self.state.lock().expect("fake lock");
        if s.panic_on_stat {
            // Released before the panic, so the lock is not poisoned.
            drop(s);
            reader_panics();
        }
        if s.stuck {
            s.stuck_in_stat = true;
            self.polled.notify_all();
            while s.stuck {
                s = self.polled.wait(s).expect("fake lock");
            }
            s.stuck_in_stat = false;
        }
        if let Some(delay) = s.stat_delay {
            s.stuck_in_stat = true;
            self.polled.notify_all();
            // Slept unlocked, so the test can see it and the loop never waits
            // on the fake.
            drop(s);
            std::thread::sleep(delay);
            s = self.state.lock().expect("fake lock");
            s.stuck_in_stat = false;
        }
        s.stats += 1;
        self.polled.notify_all();
        anyhow::ensure!(!s.fail_stat, "too many open files");
        Ok(s.sessions
            .iter()
            .map(|(id, (_, stamp))| {
                let file = Some(SessionFileStamp {
                    modified: None,
                    len: *stamp,
                });
                LspSessionStat {
                    id: id.clone(),
                    meta: file,
                    status: file,
                }
            })
            .collect())
    }

    fn lock_held(&self, _id: &str) -> bool {
        false
    }

    fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>> {
        let mut s = self.state.lock().expect("fake lock");
        *s.snapshots.entry(id.to_owned()).or_default() += 1;
        match s.sessions.get(id).map(|(r, _)| r.clone()) {
            Some(FakeRead::Ok(session)) => Ok(Some(session)),
            Some(FakeRead::Err) => anyhow::bail!("status.json: EOF while parsing"),
            Some(FakeRead::Gone) | None => Ok(None),
        }
    }
}

impl FakeSessions {
    /// Put `session` (replacing one of the same id), with file stamp `stamp`.
    fn put(&self, session: LspSession, stamp: u64) {
        let id = session.id.clone();
        self.put_read(&id, FakeRead::Ok(session), stamp);
    }

    fn put_read(&self, id: &str, read: FakeRead, stamp: u64) {
        self.state
            .lock()
            .expect("fake lock")
            .sessions
            .insert(id.to_owned(), (read, stamp));
    }

    fn remove(&self, id: &str) {
        self.state.lock().expect("fake lock").sessions.remove(id);
    }

    fn stats(&self) -> usize {
        self.state.lock().expect("fake lock").stats
    }

    fn snapshots(&self, id: &str) -> usize {
        self.state
            .lock()
            .expect("fake lock")
            .snapshots
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    fn total_snapshots(&self) -> usize {
        self.state
            .lock()
            .expect("fake lock")
            .snapshots
            .values()
            .sum()
    }

    /// Wait (bounded) until polled at least `n` times.
    fn wait_polls(&self, n: usize) {
        let deadline = std::time::Instant::now() + TIMEOUT;
        let mut s = self.state.lock().expect("fake lock");
        while s.stats < n {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                panic!("polled {} times, waited for {n}", s.stats);
            };
            s = self.polled.wait_timeout(s, left).expect("fake lock").0;
        }
    }

    /// Make every later `stat` block, or let a blocked one return.
    fn set_stuck(&self, stuck: bool) {
        self.state.lock().expect("fake lock").stuck = stuck;
        self.polled.notify_all();
    }

    /// Make every later `stat` take `delay`.
    fn set_stat_delay(&self, delay: Option<Duration>) {
        self.state.lock().expect("fake lock").stat_delay = delay;
    }

    /// Wait (bounded) until a `stat` is blocked.
    fn wait_stuck(&self) {
        let deadline = std::time::Instant::now() + TIMEOUT;
        let mut s = self.state.lock().expect("fake lock");
        while !s.stuck_in_stat {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                panic!("no stat blocked");
            };
            s = self.polled.wait_timeout(s, left).expect("fake lock").0;
        }
    }
}

/// A session of workspace `root`, live or not.
fn session(id: &str, root: &Path, live: bool, counts: Option<LspSessionCounts>) -> LspSession {
    LspSession {
        id: id.to_owned(),
        workspace_root: Some(root.to_string_lossy().into_owned()),
        live,
        title: format!("heph run //{id}:test"),
        counts,
        now: Some(format!("//{id}:build")),
    }
}

fn counts(done: u64, total: u64, complete: bool) -> Option<LspSessionCounts> {
    Some(LspSessionCounts {
        done,
        total: Some(total),
        total_complete: complete,
    })
}

impl Lsp {
    /// A server reading `sessions` through a manual timer, not yet
    /// initialized.
    fn with_sessions(sessions: &Arc<FakeSessions>) -> (Lsp, Arc<LspManualTimer>) {
        let (timer, manual) = LspSessionTimer::manual();
        let dyn_sessions: Arc<dyn LspSessions> = Arc::<FakeSessions>::clone(sessions);
        let lsp = Lsp::with(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions {
                sessions: Some(dyn_sessions),
                session_timer: timer,
                ..plugin_buildfile::pluginbuildfile::LspRunOptions::default()
            },
        );
        (lsp, manual)
    }

    /// Initialized with server-created progress.
    fn initialize_work_done(&mut self) {
        self.initialize_with(json!({"window": {"workDoneProgress": true}}));
    }

    /// Wait until the poller started its next wait, which it does after
    /// sending a poll's view, then round-trip a request: every progress
    /// message of that poll is then collected (the loop shows a pending view
    /// before handling the next client message). Returns the wait's timeout.
    fn settle(&mut self, timer: &LspManualTimer) -> Option<Duration> {
        let wait = timer
            .next_wait(TIMEOUT)
            .expect("the poller started no wait: it hangs");
        self.barrier();
        wait
    }

    /// The `window/workDoneProgress/create` tokens the server sent, in order.
    fn created_tokens(&self) -> Vec<String> {
        self.server_requests
            .iter()
            .filter(|r| r.method == "window/workDoneProgress/create")
            .map(|r| r.params["token"].as_str().expect("string token").to_owned())
            .collect()
    }

    /// The `$/progress` values sent on `token`, in order.
    fn progress_on(&self, token: &str) -> Vec<Value> {
        self.progress
            .iter()
            .filter(|p| p["token"] == json!(token))
            .map(|p| p["value"].clone())
            .collect()
    }
}

fn kinds(values: &[Value]) -> Vec<&str> {
    values
        .iter()
        .map(|v| v["kind"].as_str().expect("kind"))
        .collect()
}

const LIVE: Option<Duration> = Some(Duration::from_secs(1));
const IDLE: Option<Duration> = Some(Duration::from_secs(5));
/// How long shutdown waits for the poller thread (`STOP_TIMEOUT`).
const STOP: Duration = Duration::from_secs(1);
/// What a loaded CI runner adds to a shutdown on top of [`STOP`].
const STOP_MARGIN: Duration = Duration::from_secs(2);

#[test]
fn lsp_session_progress_lifecycle() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, counts(3, 10, false)), 1);
    fake.put(session("other", Path::new("/elsewhere"), true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);

    assert_eq!(lsp.created_tokens(), ["heph/session/a"]);
    let begin = lsp.progress_on("heph/session/a");
    assert_eq!(kinds(&begin), ["begin"]);
    assert_eq!(begin[0]["title"], "heph run //a:test");
    assert_eq!(begin[0]["message"], "3/~10 · //a:build");
    assert_eq!(begin[0]["cancellable"], false);
    assert!(
        begin[0].get("percentage").is_none_or(Value::is_null),
        "no percentage while the total is provisional: {begin:?}"
    );

    fake.put(session("a", &root, true, counts(5, 10, true)), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    let report = lsp.progress_on("heph/session/a");
    assert_eq!(kinds(&report), ["begin", "report"]);
    assert_eq!(report[1]["percentage"], 50);
    assert_eq!(report[1]["message"], "5/10 · //a:build");
    assert_eq!(report[1]["cancellable"], false);

    // Unchanged: nothing sent.
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(lsp.progress_on("heph/session/a").len(), 2);

    fake.put(session("a", &root, false, counts(10, 10, true)), 3);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    assert_eq!(
        kinds(&lsp.progress_on("heph/session/a")),
        ["begin", "report", "end"]
    );
    assert!(
        lsp.progress
            .iter()
            .all(|p| p["token"] == json!("heph/session/a")),
        "another workspace's session shows nothing: {:?}",
        lsp.progress
    );
    assert_eq!(lsp.created_tokens(), ["heph/session/a"]);
}

#[test]
fn lsp_session_poll_cadence() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE, "1 s with a live session");
    assert_eq!(fake.stats(), 1);

    fake.put(session("a", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE, "5 s once none is live");
    assert_eq!(fake.stats(), 2);

    lsp.notify("heph/windowFocus", json!({"focused": false}));
    assert_eq!(
        lsp.settle(&timer),
        None,
        "no timeout while unfocused with nothing shown"
    );
    assert_eq!(fake.stats(), 2, "losing focus polls nothing");

    // A session starts while the window is away: nothing reads it until
    // focus comes back, and then at once, with no wait elapsing.
    fake.put(session("b", &root, true, None), 1);
    lsp.notify("heph/windowFocus", json!({"focused": true}));
    fake.wait_polls(3);
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.stats(), 3, "one poll on regained focus");
    assert_eq!(lsp.created_tokens(), ["heph/session/a", "heph/session/b"]);

    // Focus while focused is no reason to poll.
    lsp.notify("heph/windowFocus", json!({"focused": true}));
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.stats(), 3);
}

/// An unfocused window can still be on screen (a second monitor): a session
/// shown when focus left gets its `end` without waiting for focus.
#[test]
fn lsp_session_ends_while_unfocused() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);

    lsp.notify("heph/windowFocus", json!({"focused": false}));
    assert_eq!(
        lsp.settle(&timer),
        IDLE,
        "still polled, slower, while an item is shown"
    );
    assert_eq!(fake.stats(), 1, "losing focus polls nothing by itself");

    fake.put(session("a", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), None, "nothing shown: no more polls");
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin", "end"]);
    assert_eq!(fake.stats(), 2);
}

/// While unfocused, polling lasts until the last item shown has ended, and
/// regained focus polls at once and restores the live cadence.
#[test]
fn lsp_session_unfocused_polls_until_last_item_ends() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    fake.put(session("b", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    lsp.notify("heph/windowFocus", json!({"focused": false}));
    assert_eq!(lsp.settle(&timer), IDLE);

    fake.put(session("a", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE, "b is still shown");
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin", "end"]);
    assert_eq!(kinds(&lsp.progress_on("heph/session/b")), ["begin"]);

    lsp.notify("heph/windowFocus", json!({"focused": true}));
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.stats(), 3, "one poll on regained focus");

    lsp.notify("heph/windowFocus", json!({"focused": false}));
    assert_eq!(lsp.settle(&timer), IDLE);
    fake.remove("b");
    timer.elapse();
    assert_eq!(lsp.settle(&timer), None, "the last item ended");
    assert_eq!(kinds(&lsp.progress_on("heph/session/b")), ["begin", "end"]);
}

/// A listing that fails while unfocused does not stop the polls: the next one
/// that succeeds shows the still running session again.
#[test]
fn lsp_session_unfocused_recovers_from_a_failed_listing() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    lsp.notify("heph/windowFocus", json!({"focused": false}));
    assert_eq!(lsp.settle(&timer), IDLE);

    fake.state.lock().expect("fake lock").fail_stat = true;
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE, "retried without focus");

    fake.state.lock().expect("fake lock").fail_stat = false;
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    let tokens = lsp.created_tokens();
    let shown = tokens.last().expect("a token");
    assert_eq!(kinds(&lsp.progress_on(shown)), ["begin"], "a is shown");

    fake.put(session("a", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), None);
    assert_eq!(kinds(&lsp.progress_on(shown)), ["begin", "end"]);
}

#[test]
fn lsp_session_idle_without_focus_notification() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), IDLE, "focused by default, and idle");
    assert_eq!(fake.stats(), 1);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    assert_eq!(fake.stats(), 2, "polled on the idle cadence");
}

#[test]
fn lsp_session_no_work_done_progress() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, _timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, counts(1, 2, true)), 1);
    fake.state.lock().expect("fake lock").rows = vec![json!({"id": "a"})];
    lsp.initialize();
    lsp.notify("heph/windowFocus", json!({"focused": false}));
    lsp.notify("heph/windowFocus", json!({"focused": true}));
    lsp.barrier();
    assert!(lsp.progress.is_empty(), "{:?}", lsp.progress);
    assert!(lsp.created_tokens().is_empty());
    assert_eq!(fake.stats(), 0, "nothing to show, so nothing is read");
    // `heph/sessions` needs no progress support.
    assert_eq!(
        lsp.request("heph/sessions", Value::Null),
        json!([{"id": "a"}])
    );
    lsp.shutdown_and_exit().expect("clean exit");
}

#[test]
fn lsp_session_crashed_not_shown_forever() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, counts(1, 4, true)), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin"]);

    // The owner died: its lock is free, no end was written, no file changed.
    fake.put(session("a", &root, false, counts(1, 4, true)), 1);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin", "end"]);

    let reads = fake.snapshots("a");
    for _ in 0..3 {
        timer.elapse();
        assert_eq!(lsp.settle(&timer), IDLE);
    }
    assert_eq!(
        fake.snapshots("a"),
        reads,
        "an unchanged dead session is not read again"
    );
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin", "end"]);
}

#[test]
fn lsp_session_torn_status() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    for id in ["torn", "removed", "vanished"] {
        fake.put(session(id, &root, true, None), 1);
    }
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(lsp.created_tokens().len(), 3);

    fake.put_read("torn", FakeRead::Err, 2);
    // Listed by the stat, gone by the read.
    fake.put_read("removed", FakeRead::Gone, 2);
    fake.remove("vanished");
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    for id in ["torn", "removed", "vanished"] {
        assert_eq!(
            kinds(&lsp.progress_on(&format!("heph/session/{id}"))),
            ["begin", "end"],
            "{id}"
        );
    }
    timer.elapse();
    assert_eq!(lsp.settle(&timer), IDLE);
    assert_eq!(
        lsp.progress.len(),
        6,
        "no stale progress: {:?}",
        lsp.progress
    );

    // Readable again: shown again, on a token never used before.
    fake.put(session("torn", &root, true, None), 3);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(
        lsp.created_tokens().last().map(String::as_str),
        Some("heph/session/torn/1")
    );
}

#[test]
fn lsp_session_unreadable_read_again_only_when_changed() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    // Half created (no readable `meta.json` yet), and torn.
    fake.put_read("half", FakeRead::Gone, 1);
    fake.put_read("torn", FakeRead::Err, 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), IDLE);
    for _ in 0..3 {
        timer.elapse();
        assert_eq!(lsp.settle(&timer), IDLE);
    }
    assert_eq!(fake.stats(), 4);
    assert_eq!(
        (fake.snapshots("half"), fake.snapshots("torn")),
        (1, 1),
        "an unreadable session whose files did not change is not read again"
    );

    // Its files changed: read again, and shown.
    fake.put(session("half", &root, true, None), 2);
    fake.put(session("torn", &root, true, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!((fake.snapshots("half"), fake.snapshots("torn")), (2, 2));
    assert_eq!(
        lsp.created_tokens(),
        ["heph/session/half", "heph/session/torn"]
    );
}

/// How long after its last read an ended session is read again
/// (`STALE_REREAD`).
const STALE: Duration = Duration::from_secs(30);

#[test]
fn lsp_session_ended_read_again_on_a_slow_timer() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, false, None), 1);
    fake.put(session("foreign", Path::new("/elsewhere"), false, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), IDLE);

    // It is live now, but no file moved and the probe answers not held.
    fake.put(session("a", &root, true, None), 1);
    let idle = IDLE.expect("a timed wait");
    let polls = STALE.as_secs() / idle.as_secs();
    for _ in 1..polls {
        timer.elapse();
        assert_eq!(lsp.settle(&timer), IDLE);
    }
    assert_eq!(fake.snapshots("a"), 1, "not read again before the interval");
    assert!(lsp.created_tokens().is_empty());

    timer.elapse();
    assert_eq!(
        lsp.settle(&timer),
        LIVE,
        "read again once the interval passed: live"
    );
    assert_eq!(fake.snapshots("a"), 2);
    assert_eq!(lsp.created_tokens(), ["heph/session/a"]);
    assert_eq!(
        fake.snapshots("foreign"),
        1,
        "another workspace's session is never read again"
    );
}

#[test]
fn lsp_two_sessions_distinct_tokens() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    fake.put(session("b", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    // A listing on the same client reports on a token of its own.
    assert_eq!(complete_app_targets(&mut lsp, APP_BUILD, None), ["//app:x"]);
    let tokens = lsp.created_tokens();
    let sessions: Vec<&String> = tokens
        .iter()
        .filter(|t| t.starts_with("heph/session/"))
        .collect();
    assert_eq!(sessions, ["heph/session/a", "heph/session/b"]);
    assert!(
        tokens.iter().any(|t| t.starts_with("heph/listing/")),
        "the listing reported on its own token: {tokens:?}"
    );

    fake.put(session("a", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE, "b is still live");
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin", "end"]);
    assert_eq!(kinds(&lsp.progress_on("heph/session/b")), ["begin"]);
}

#[test]
fn lsp_poll_ignores_finished_sessions_unchanged() {
    const FINISHED: usize = 1_000;
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    for i in 0..FINISHED {
        fake.put(session(&format!("done{i:04}"), &root, false, None), 1);
    }
    fake.put(session("foreign", Path::new("/elsewhere"), true, None), 1);
    fake.put(session("live", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.total_snapshots(), FINISHED + 2, "each read once");

    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.stats(), 2, "one stat pass per poll");
    assert_eq!(fake.snapshots("live"), 2, "the live one is read every poll");
    assert_eq!(fake.snapshots("foreign"), 1, "workspace_root is read once");
    assert_eq!(
        fake.total_snapshots(),
        FINISHED + 3,
        "finished ones are not read"
    );

    // One finished session's files changed: it alone is read again.
    fake.put(session("done0007", &root, false, None), 2);
    timer.elapse();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(fake.snapshots("done0007"), 2);
    assert_eq!(fake.total_snapshots(), FINISHED + 5);
}

#[test]
fn lsp_session_poller_stops_on_shutdown() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();

    // The begin arrives with no client message sent after `initialized`:
    // the loop woke on the poller's view.
    let deadline = std::time::Instant::now() + TIMEOUT;
    while lsp.progress_on("heph/session/a").is_empty() {
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
            panic!("no progress without a client message");
        };
        match lsp.client.receiver.recv_timeout(left) {
            Ok(Message::Notification(n)) if n.method == "$/progress" => {
                lsp.progress.push(n.params);
            }
            Ok(Message::Request(r)) => lsp.server_requests.push(r),
            Ok(_) => {}
            Err(e) => panic!("no progress without a client message: {e}"),
        }
    }
    assert_eq!(timer.next_wait(TIMEOUT), Some(LIVE));

    lsp.shutdown_and_exit().expect("clean exit");
    // `run_with` returned: the poller thread was joined, so it no longer
    // holds the sessions; the test's handle is the only one left.
    assert_eq!(
        Arc::strong_count(&fake),
        1,
        "the poller thread outlived the server"
    );
    let polls = fake.stats();
    timer.elapse();
    assert_eq!(fake.stats(), polls, "nothing is read after exit");
}

#[test]
fn lsp_session_poller_stuck_in_a_read_does_not_block_shutdown() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);

    // The next poll's stat never returns, as on a hung network mount.
    fake.set_stuck(true);
    timer.elapse();
    fake.wait_stuck();

    let started = std::time::Instant::now();
    lsp.shutdown_and_exit()
        .expect("shutdown completes with the poller stuck");
    let waited = started.elapsed();
    assert!(
        waited >= STOP && waited < STOP + STOP_MARGIN,
        "shutdown waited {waited:?} on a stuck poller, not its {STOP:?} bound"
    );
    // The stuck thread was left behind, still holding the sessions.
    assert_eq!(
        Arc::strong_count(&fake),
        2,
        "only the test and the detached poller hold the sessions"
    );
    // Let it go: it finds the loop gone and returns.
    fake.set_stuck(false);
}

#[test]
fn lsp_session_poller_in_a_slow_read_is_joined_on_shutdown() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);

    // The next poll's stat is slow but finite, well inside the stop bound.
    fake.set_stat_delay(Some(Duration::from_millis(300)));
    timer.elapse();
    fake.wait_stuck();

    let started = std::time::Instant::now();
    lsp.shutdown_and_exit().expect("clean exit");
    let waited = started.elapsed();
    // Waited for the stat and joined the thread as it returned, rather than
    // leaving it behind at the bound.
    assert!(
        waited < STOP,
        "shutdown waited {waited:?}: the poller was left behind, not joined"
    );
    assert_eq!(
        Arc::strong_count(&fake),
        1,
        "joined: the poller no longer holds the sessions"
    );
}

#[test]
fn lsp_session_poller_death_ends_progress() {
    let fake = Arc::new(FakeSessions::default());
    let (mut lsp, timer) = Lsp::with_sessions(&fake);
    let root = lsp.root();
    fake.put(session("a", &root, true, None), 1);
    lsp.initialize_work_done();
    assert_eq!(lsp.settle(&timer), LIVE);
    assert_eq!(kinds(&lsp.progress_on("heph/session/a")), ["begin"]);

    // The poller dies with `a` shown: no view says `a` ended, so the item
    // would spin in the editor until it restarts the server.
    fake.state.lock().expect("fake lock").panic_on_stat = true;
    timer.elapse();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while kinds(&lsp.progress_on("heph/session/a")) != ["begin", "end"] {
        assert!(
            std::time::Instant::now() < deadline,
            "the poller died and the progress never ended: {:?}",
            lsp.progress
        );
        std::thread::sleep(Duration::from_millis(10));
        lsp.barrier();
    }
    // The server outlives its poller.
    assert_eq!(lsp.request("heph/sessions", Value::Null), json!([]));
    lsp.shutdown_and_exit().expect("clean exit");
}

// ---------------------------------------------------------------------------
// Lenses, `heph/fileTargets` and target docs (`docs/LSP.md`, "Lenses").
// ---------------------------------------------------------------------------

/// The source file the lens tests resolve.
const TEST_FILE: &str = "go/pay/charge_test.go";
/// [`TEST_FILE`] on disk.
const TEST_DISK: &str = "package pay\n";
/// [`TEST_FILE`] as the editor holds it, unsaved.
const TEST_BUFFER: &str = "package pay\n\nfunc TestCharge(t *testing.T) {}\n";

/// A client that takes `workspace/codeLens/refresh` and registers file
/// watchers dynamically.
fn lens_caps() -> Value {
    json!({"workspace": {
        "codeLens": {"refreshSupport": true},
        "didChangeWatchedFiles": {"dynamicRegistration": true},
    }})
}

/// The opt-in: the client runs `heph.run`.
fn run_command() -> Value {
    json!({"runCommand": true})
}

/// One resolver row for `addr`, as the engine builds it.
fn row(lsp: &Lsp, addr: &str, title: &str, at: At) -> Row {
    Row {
        addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
        title: Arc::from(title),
        doc: Arc::from(format!("{title}\n\nIn your terminal.").as_str()),
        at,
        argv: vec![
            "/opt/heph/bin/heph".to_string(),
            "run".to_string(),
            addr.to_string(),
        ],
        cwd: lsp.root(),
        entrypoint: true,
        cached: false,
        endpoints: Vec::new(),
    }
}

/// [`TEST_FILE`]'s rows: the file's own target, then one test function's,
/// debuggable, on line 3.
fn test_rows(lsp: &Lsp) -> Vec<Row> {
    let mut one = row(
        lsp,
        "//go/pay:test_run@test=TestCharge",
        "Run test",
        At::Symbol {
            line: 3,
            end_line: 3,
            symbol: Arc::from("TestCharge"),
        },
    );
    // Declared out of name order: rows carry them sorted, as the meta does.
    let checked = hplugin::provider::TargetMeta::check(&hplugin::provider::MetaDecl {
        endpoints: vec![
            hplugin::provider::EndpointDecl {
                name: "inspect".into(),
                protocol: "v8-inspector".into(),
                port: 9229,
                program: None,
            },
            hplugin::provider::EndpointDecl {
                name: "debug".into(),
                protocol: "delve".into(),
                port: 2345,
                program: None,
            },
        ],
        ..Default::default()
    })
    .expect("valid")
    .meta
    .expect("declares endpoints");
    one.endpoints = checked.endpoints;
    vec![
        row(lsp, "//go/pay:test_file", "Test this file", At::File),
        one,
    ]
}

/// A checked meta with `doc` and `params`, as a provider's `get` returns it.
fn meta(doc: &str, params: &[(&str, Option<&str>)]) -> Arc<TargetMeta> {
    let decl = MetaDecl {
        doc: Some(doc.to_string()),
        params: params
            .iter()
            .map(|(n, d)| (n.to_string(), d.map(str::to_string)))
            .collect(),
        ..MetaDecl::default()
    };
    let checked = TargetMeta::check(&decl).expect("a valid meta");
    Arc::new(checked.meta.expect("a declared meta"))
}

/// Open [`TEST_FILE`] with [`TEST_DISK`] on disk and [`TEST_BUFFER`] in the
/// editor, unsaved.
fn open_test_file(lsp: &mut Lsp) -> Doc {
    let doc = lsp.open(TEST_FILE, TEST_DISK);
    lsp.change(&doc, TEST_BUFFER)
}

fn code_lens(lsp: &mut Lsp, uri: &str) -> Vec<Value> {
    let result = lsp.request(
        "textDocument/codeLens",
        json!({"textDocument": {"uri": uri}}),
    );
    result
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("codeLens answered {result}"))
}

fn lens_titles(lenses: &[Value]) -> Vec<String> {
    lenses
        .iter()
        .map(|l| l["command"]["title"].as_str().expect("title").to_string())
        .collect()
}

const CREATED: u8 = 1;
const CHANGED: u8 = 2;
const DELETED: u8 = 3;

/// `workspace/didChangeWatchedFiles` for root-relative `(file, type)` pairs.
fn files_changed(lsp: &Lsp, changes: &[(&str, u8)]) {
    let changes: Vec<Value> = changes
        .iter()
        .map(|(rel, typ)| json!({"uri": lsp.uri(rel), "type": typ}))
        .collect();
    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": changes}),
    );
}

/// For the same unsaved buffer, each lens carries exactly the row
/// `heph/fileTargets` returns (the JSON `heph inspect file --json` prints),
/// at that row's line and titled with its title; and the buffer, not the
/// disk, reaches the resolver, edits included (I8).
///
/// Deviation from the spec's row: plugin-buildfile cannot link the engine,
/// so the lenses are compared with `heph/fileTargets` over the fake
/// resolver, which renders rows through the same `row_json` as the engine's
/// `heph inspect file`. The comparison with the real engine belongs in a
/// `crates/e2e` test.
#[test]
fn lsp_codelens_matches_inspect() {
    // This test is about what a lens carries, not when: wait for the rows.
    let mut lsp = Lsp::with_lens_wait(TIMEOUT);
    lsp.initialize_with_options(lens_caps(), run_command());
    lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
    let doc = open_test_file(&mut lsp);

    let lenses = code_lens(&mut lsp, &doc.uri);
    let inspect = lsp.request("heph/fileTargets", json!({"uri": doc.uri}));
    let rows = inspect["rows"].as_array().expect("rows").clone();
    assert_eq!(rows.len(), 2, "{inspect}");
    let carried: Vec<Value> = lenses
        .iter()
        .map(|l| l["command"]["arguments"][0].clone())
        .collect();
    assert_eq!(carried, rows, "a lens carries its `heph/fileTargets` row");
    for (lens, row) in lenses.iter().zip(&rows) {
        assert_eq!(lens["command"]["command"], "heph.run", "{lens}");
        assert_eq!(lens["command"]["title"], row["title"], "{lens}");
        assert_eq!(
            lens["command"]["arguments"].as_array().map(Vec::len),
            Some(1)
        );
        // The row's line is 1-based, the lens's 0-based; a file row sits at
        // the top.
        let line = row["at"]["line"].as_u64().map_or(0, |l| l - 1);
        let at = json!({"line": line, "character": 0});
        assert_eq!(lens["range"], json!({"start": at, "end": at}), "{lens}");
    }
    // The argument contract a client reads.
    assert_eq!(
        rows[1]["at"],
        json!({"kind": "symbol", "line": 3, "end_line": 3, "symbol": "TestCharge"})
    );
    // `lsp_rows_carry_endpoints`: sorted by name, no `debug` (I8).
    assert_eq!(
        rows[1]["endpoints"],
        json!([
            {"name": "debug", "protocol": "delve", "port": 2345},
            {"name": "inspect", "protocol": "v8-inspector", "port": 9229},
        ])
    );
    assert_eq!(rows[0]["endpoints"], json!([]));
    assert!(rows[1].get("debug").is_none(), "{}", rows[1]);
    assert_eq!(
        rows[0]["argv"],
        json!(["/opt/heph/bin/heph", "run", "//go/pay:test_file"])
    );
    assert_eq!(rows[0]["cwd"], json!(lsp.root().to_string_lossy()));

    // Both resolved the unsaved buffer.
    let queries = lsp.attached.queries();
    assert_eq!(queries.len(), 2);
    for q in &queries {
        assert_eq!(q.file, TEST_FILE);
        assert_eq!(q.text.as_deref(), Some(TEST_BUFFER.as_bytes()));
    }

    // An unsaved edit reaches the next lens.
    let edited = lsp.change(&doc, "package pay\n\n\nfunc TestCharge(t *testing.T) {}\n");
    code_lens(&mut lsp, &edited.uri);
    let queries = lsp.attached.queries();
    assert_eq!(queries.len(), 3, "the edit resolved again");
    assert_eq!(queries[2].text.as_deref(), Some(edited.text.as_bytes()));
}

/// A lens runs `heph.run`, a client command. A client that did not say it
/// runs it gets no lens provider, no lens and no file watcher, and its
/// codeLens never reaches the resolver; `heph/fileTargets` is not gated.
#[test]
fn lsp_codelens_opt_in() {
    for options in [
        Value::Null,
        json!({}),
        json!({"runCommand": false}),
        json!({"runCommand": "true"}),
    ] {
        let mut lsp = Lsp::new();
        let init = lsp.initialize_with_options(lens_caps(), options.clone());
        assert!(
            init["capabilities"]
                .get("codeLensProvider")
                .is_none_or(Value::is_null),
            "{options}: {init}"
        );
        lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
        let doc = open_test_file(&mut lsp);
        assert_eq!(
            code_lens(&mut lsp, &doc.uri),
            Vec::<Value>::new(),
            "{options}"
        );
        assert!(
            lsp.attached.queries().is_empty(),
            "{options}: the codeLens reached the resolver"
        );
        let found = lsp.request("heph/fileTargets", json!({"uri": doc.uri}));
        assert_eq!(found["rows"].as_array().map(Vec::len), Some(2), "{options}");
        assert_eq!(
            lsp.server_requests_of("client/registerCapability"),
            0,
            "{options}: a watcher for no lenses"
        );
    }

    let mut lsp = Lsp::with_lens_wait(TIMEOUT);
    let init = lsp.initialize_with_options(lens_caps(), run_command());
    assert_eq!(
        init["capabilities"]["codeLensProvider"],
        json!({"resolveProvider": false})
    );
    lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
    let doc = open_test_file(&mut lsp);
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file", "Run test"]
    );
    let watch = lsp.next_server_request("client/registerCapability");
    assert_eq!(
        watch.params["registrations"][0]["method"],
        "workspace/didChangeWatchedFiles"
    );
    assert_eq!(
        watch.params["registrations"][0]["registerOptions"],
        json!({"watchers": [{"globPattern": "**/*"}]})
    );
}

/// A cold resolution never holds the loop: the codeLens answers what is
/// cached (nothing yet) once the wait is over, other requests are answered
/// while the resolver is still blocked, and when the rows land the client
/// is sent `workspace/codeLens/refresh` and the next codeLens has them.
#[test]
fn lens_cold_does_not_block_loop() {
    let mut lsp = Lsp::with_lens_wait(Duration::from_millis(50));
    lsp.initialize_with_options(lens_caps(), run_command());
    lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
    let gate = lsp.attached.gate();
    let doc = open_test_file(&mut lsp);

    let started = std::time::Instant::now();
    assert_eq!(code_lens(&mut lsp, &doc.uri), Vec::<Value>::new());
    // The resolver never returns while gated: the answer came from the
    // wait running out, long before the harness's own timeout.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the codeLens waited {:?}",
        started.elapsed()
    );
    lsp.attached.wait_queries(1);

    // The loop is free while the resolver is blocked.
    let build = lsp.open(
        "go/pay/BUILD",
        "target(name = \"te│st_run\", driver = \"exec\", doc = \"Run test\")\n",
    );
    assert!(
        hover_text(&lsp.hover(&build)).contains("**Run test**"),
        "a hover while the lenses resolve"
    );
    assert_eq!(code_lens(&mut lsp, &doc.uri), Vec::<Value>::new());
    assert_eq!(
        lsp.server_requests_of("workspace/codeLens/refresh"),
        0,
        "a refresh before anything landed"
    );

    gate.release();
    lsp.next_server_request("workspace/codeLens/refresh");
    // The refresh is sent once the worker has nothing left to resolve: the
    // second codeLens, on the text already in flight, queued nothing.
    assert_eq!(
        lsp.attached.queries().len(),
        1,
        "the text in flight was resolved again"
    );
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file", "Run test"]
    );
}

/// What can change a listing (a file created or deleted in a package, a
/// BUILD, `.star` or config file) reaches the engine's `invalidate_changed`,
/// and the open file's lenses resolve again and are refreshed. A source
/// edit, saved or seen by the watcher, needs neither, and nothing under a
/// hidden directory counts.
#[test]
fn lsp_listing_invalidation() {
    let mut lsp = Lsp::with_lens_wait(TIMEOUT);
    lsp.initialize_with_options(lens_caps(), run_command());
    let rows = test_rows(&lsp);
    lsp.attached.set_rows(TEST_FILE, rows[..1].to_vec());
    let doc = open_test_file(&mut lsp);
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file"]
    );
    assert_eq!(lsp.attached.queries().len(), 1);

    // A source edit changes no listing.
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": doc.uri}}),
    );
    files_changed(&lsp, &[(TEST_FILE, CHANGED)]);
    // A build writes thousands of files under hidden directories.
    files_changed(
        &lsp,
        &[
            (".git/index.lock", CREATED),
            ("go/.cache/x_test.go", CREATED),
            (".heph/cache/a/b", DELETED),
        ],
    );
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file"]
    );
    assert_eq!(lsp.attached.queries().len(), 1, "the lens was reused");
    assert_eq!(lsp.attached.invalidated(), Vec::<String>::new());
    assert_eq!(lsp.server_requests_of("workspace/codeLens/refresh"), 0);

    // A new test file in the package: the lenses resolve again (the engine
    // now lists a second target) and the client is told.
    lsp.attached.set_rows(TEST_FILE, rows);
    files_changed(&lsp, &[("go/pay/refund_test.go", CREATED)]);
    lsp.next_server_request("workspace/codeLens/refresh");
    assert_eq!(lsp.attached.queries().len(), 2);
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file", "Run test"]
    );
    assert_eq!(lsp.attached.queries().len(), 2, "served what landed");

    // Each other change that can change a listing: a save (`None`), or a
    // watcher event. A `.star` module or the config file can change every
    // package: the LSP drops every package's cache itself, since the engine
    // names no plugin's files.
    assert_eq!(lsp.attached.invalidated_all(), 0);
    let changes = [
        ("go/pay/BUILD", None),
        ("go/pay/BUILD", Some(CHANGED)),
        ("tools/defs.star", None),
        ("tools/defs.star", Some(CHANGED)),
        (".hephconfig", Some(CHANGED)),
        ("go/pay/refund_test.go", Some(DELETED)),
    ];
    for (i, (rel, event)) in changes.iter().enumerate() {
        let all_before = lsp.attached.invalidated_all();
        match event {
            None => lsp.notify(
                "textDocument/didSave",
                json!({"textDocument": {"uri": lsp.uri(rel)}}),
            ),
            Some(typ) => files_changed(&lsp, &[(rel, *typ)]),
        }
        lsp.next_server_request("workspace/codeLens/refresh");
        assert_eq!(
            lsp.attached.invalidated().last().map(String::as_str),
            Some(*rel)
        );
        assert_eq!(lsp.attached.queries().len(), 3 + i, "{rel}: resolved again");
        let every_package = rel.ends_with(".star") || *rel == ".hephconfig";
        assert_eq!(
            lsp.attached.invalidated_all() - all_before,
            usize::from(every_package),
            "{rel}: every package"
        );
    }
    assert_eq!(lsp.attached.invalidated().len(), 1 + changes.len());
}

/// An unchanged buffer reaches the resolver as one allocation, the open
/// document's own, whatever asks for it: a lens, `heph/fileTargets`, or a
/// lens resolved again after an invalidation. No request copies the text.
#[test]
fn lsp_unchanged_buffer_is_never_copied() {
    let mut lsp = Lsp::with_lens_wait(TIMEOUT);
    lsp.initialize_with_options(lens_caps(), run_command());
    lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
    let doc = open_test_file(&mut lsp);
    code_lens(&mut lsp, &doc.uri);
    lsp.request("heph/fileTargets", json!({"uri": doc.uri}));
    lsp.request("heph/fileTargets", json!({"uri": doc.uri, "line": 3}));
    files_changed(&lsp, &[("go/pay/refund_test.go", CREATED)]);
    lsp.next_server_request("workspace/codeLens/refresh");
    code_lens(&mut lsp, &doc.uri);

    let texts: Vec<Arc<[u8]>> = lsp
        .attached
        .queries()
        .into_iter()
        .map(|q| q.text.expect("the open buffer"))
        .collect();
    assert_eq!(texts.len(), 4, "lens, two fileTargets, lens again");
    assert_eq!(&*texts[0], TEST_BUFFER.as_bytes());
    for (i, t) in texts.iter().enumerate() {
        assert!(Arc::ptr_eq(&texts[0], t), "query {i} copied the buffer");
    }
}

/// A change resolves again only the open files under the directory it was
/// in, whose owners are the packages it can change: a file created in
/// another directory, a sibling sharing a name prefix, or a subdirectory
/// reaches the engine but leaves the open file's lens as it was. A change in
/// a parent directory, whose package also owns the file, resolves it again.
#[test]
fn lsp_lens_invalidation_is_scoped() {
    let mut lsp = Lsp::with_lens_wait(TIMEOUT);
    lsp.initialize_with_options(lens_caps(), run_command());
    let rows = test_rows(&lsp);
    lsp.attached.set_rows(TEST_FILE, rows[..1].to_vec());
    let doc = open_test_file(&mut lsp);
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file"]
    );
    assert_eq!(lsp.attached.queries().len(), 1);

    let elsewhere = [
        "docs/x_test.go",
        "go/payments/x_test.go",
        "go/pay/sub/y_test.go",
    ];
    for rel in elsewhere {
        files_changed(&lsp, &[(rel, CREATED)]);
    }
    // Waits for a resolution, if any started: none did.
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file"]
    );
    assert_eq!(lsp.attached.queries().len(), 1, "the lens was reused");
    assert_eq!(lsp.attached.invalidated(), elsewhere, "the engine was told");

    lsp.attached.set_rows(TEST_FILE, rows);
    files_changed(&lsp, &[("go/x_test.go", CREATED)]);
    lsp.next_server_request("workspace/codeLens/refresh");
    assert_eq!(lsp.server_requests_of("workspace/codeLens/refresh"), 0);
    assert_eq!(lsp.attached.queries().len(), 2);
    assert_eq!(
        lens_titles(&code_lens(&mut lsp, &doc.uri)),
        ["Test this file", "Run test"]
    );
}

/// `heph/fileTargets {uri, line?, explain?}`: the line is 1-based and passes
/// to the resolver as is, `explain` too; an open file resolves its buffer,
/// a closed one the disk. A bad request is `InvalidParams` before the
/// resolver; the resolver's refusal is `InvalidParams` and its failure
/// `RequestFailed`. No opt-in needed.
#[test]
fn lsp_file_targets_contract() {
    let mut lsp = Lsp::start();
    lsp.attached.set_rows(TEST_FILE, test_rows(&lsp));
    lsp.write(TEST_FILE, TEST_DISK);
    let uri = lsp.uri(TEST_FILE);
    let last_query = |lsp: &Lsp| lsp.attached.queries().pop().expect("a query");

    let found = lsp.request(
        "heph/fileTargets",
        json!({"uri": uri, "line": 3, "explain": true}),
    );
    let q = last_query(&lsp);
    assert_eq!(
        (q.file.as_str(), q.text.is_none(), q.line, q.explain),
        (TEST_FILE, true, Some(3), true)
    );
    let expected: Vec<Value> = test_rows(&lsp)
        .iter()
        .map(|r| row_json(r).expect("row json"))
        .collect();
    assert_eq!(found["rows"], json!(expected), "{found}");
    assert_eq!(found["line"], 3);
    assert_eq!(found["rows"][1]["at"]["line"], 3, "1-based");
    assert!(found["explain"].is_object(), "{found}");

    let found = lsp.request("heph/fileTargets", json!({"uri": uri}));
    let q = last_query(&lsp);
    assert_eq!((q.line, q.explain), (None, false));
    assert!(found["explain"].is_null(), "{found}");

    let doc = open_test_file(&mut lsp);
    lsp.request("heph/fileTargets", json!({"uri": doc.uri}));
    assert_eq!(
        last_query(&lsp).text.as_deref(),
        Some(TEST_BUFFER.as_bytes()),
        "the open buffer, unsaved"
    );

    let asked = lsp.attached.queries().len();
    for params in [
        json!({"uri": uri, "line": 0}),
        json!({"uri": "untitled:Untitled-1"}),
        json!({"uri": "file:///nonexistent-heph-root/x_test.go"}),
        json!({"line": 3}),
    ] {
        assert_eq!(
            lsp.error_code("heph/fileTargets", params.clone()),
            Some(INVALID_PARAMS),
            "{params}"
        );
    }
    assert_eq!(
        lsp.attached.queries().len(),
        asked,
        "a bad request reached the resolver"
    );

    lsp.attached.set_fail(Some(Fail::Refused));
    let err = lsp
        .request_raw("heph/fileTargets", json!({"uri": uri}))
        .response_result
        .expect_err("refused");
    assert_eq!(err.code, INVALID_PARAMS, "{err:?}");
    assert!(err.message.contains("is a directory"), "{err:?}");

    lsp.attached.set_fail(Some(Fail::Failed));
    let err = lsp
        .request_raw("heph/fileTargets", json!({"uri": uri}))
        .response_result
        .expect_err("failed");
    assert_eq!(err.code, REQUEST_FAILED, "{err:?}");
    assert!(err.message.contains("failed to list"), "{err:?}");

    // A resolver that panics still answers: the client never waits forever.
    lsp.attached.set_fail(Some(Fail::Panic));
    let err = lsp
        .request_raw("heph/fileTargets", json!({"uri": uri}))
        .response_result
        .expect_err("panicked");
    assert_eq!(err.code, REQUEST_FAILED, "{err:?}");
    assert!(err.message.contains("panicked"), "{err:?}");
}

/// `go/pay/BUILD` for the doc surfaces: a family with a doc, a param and an
/// attach entry; a target with no meta; addresses naming them and `lib`'s.
const DOC_BUILD: &str = "target(\n    \
    name = \"test_run\",\n    \
    driver = \"exec\",\n    \
    doc = \"Run test\\n\\nOne test function, uncached.\",\n    \
    params = {\"test\": heph.core.param()},\n    \
    attach = [\"*_test.go\"],\n\
    )\n\
    target(name = \"plain\", driver = \"exec\")\n\
    x = [\"//go/pay:test_run\", \"//lib:util\", \"//lib:plain\"]\n";

/// `text` with the cursor placed right after the first `after`.
fn cursor_after(text: &str, after: &str) -> String {
    assert!(text.contains(after), "{after:?} not in the fixture");
    text.replacen(after, &format!("{after}{CURSOR}"), 1)
}

/// The hover on a target's name or on an address renders its doc, then its
/// params and attach entries. The buffer's own targets read the buffer,
/// unsaved, ahead of the listing; another package's read the listing.
#[test]
fn lsp_hover_doc() {
    let mut lsp = Lsp::start();
    lsp.write(
        "lib/BUILD",
        "target(name = \"util\", driver = \"exec\")\ntarget(name = \"plain\", driver = \"exec\")\n",
    );
    lsp.attached.set_meta(
        "lib",
        "util",
        meta("Util\n\nShared helpers.", &[("mode", Some("fast"))]),
    );
    // What the listing (the disk) says; the buffer says otherwise.
    lsp.attached
        .set_meta("go/pay", "test_run", meta("Stale title", &[]));
    let test_run = "**Run test**  ·  `//go/pay:test_run`\n\n\
                    One test function, uncached.\n\n\
                    ---\n\n\
                    params: `test` (required)  \n\
                    attach: `*_test.go`";

    let doc = lsp.open("go/pay/BUILD", &cursor_after(DOC_BUILD, "\"test_r"));
    assert_eq!(hover_text(&lsp.hover(&doc)), test_run, "on the name");
    let doc = lsp.change(&doc, &cursor_after(DOC_BUILD, "\"//go/pay:te"));
    assert_eq!(hover_text(&lsp.hover(&doc)), test_run, "on the address");
    let doc = lsp.change(&doc, &cursor_after(DOC_BUILD, "\"//lib:ut"));
    assert_eq!(
        hover_text(&lsp.hover(&doc)),
        "**Util**  ·  `//lib:util`\n\nShared helpers.\n\n---\n\nparams: `mode` (default `fast`)"
    );
    let doc = lsp.change(&doc, &cursor_after(DOC_BUILD, "\"//lib:pl"));
    assert_eq!(lsp.hover(&doc), Value::Null, "a target with no meta");

    // An unsaved edit of the doc shows at once.
    let edited = DOC_BUILD.replace("Run test", "Run one test");
    let doc = lsp.change(&doc, &cursor_after(&edited, "\"//go/pay:te"));
    assert!(
        hover_text(&lsp.hover(&doc)).starts_with("**Run one test**  ·  `//go/pay:test_run`"),
        "{}",
        hover_text(&lsp.hover(&doc))
    );
}

/// `(name, detail)` of every symbol, children after their parent.
fn symbol_details(result: &Value) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for s in result.as_array().expect("symbols") {
        out.push((
            s["name"].as_str().expect("name").to_string(),
            s["detail"].as_str().map(str::to_string),
        ));
        for c in s["children"].as_array().into_iter().flatten() {
            out.push((
                c["name"].as_str().expect("name").to_string(),
                c["detail"].as_str().map(str::to_string),
            ));
        }
    }
    out
}

/// A document symbol's `detail` is its target's doc title, for a call
/// declaring one target, for each target of a call declaring several, and
/// for a listed target the buffer does not declare; a target with no doc
/// keeps what it had.
#[test]
fn lsp_symbol_detail() {
    let mut lsp = Lsp::start();
    lsp.listed.add("go/pay", &["gen_x", "gen_y"]);
    lsp.attached
        .set_meta("go/pay", "gen_x", meta("Generated thing", &[]));
    let build = "target(name = \"test_run\", driver = \"exec\", doc = \"Run test\\n\\nbody\")\n\
                 target(name = \"plain\", driver = \"exec\")\n\
                 for n in [\"a\", \"b\"]:\n    \
                     target(name = n, driver = \"exec\", doc = \"Check \" + n)\n";
    let doc = lsp.open("go/pay/BUILD", build);
    let some = |s: &str| Some(s.to_string());
    let pairs = |v: Vec<(&str, Option<String>)>| -> Vec<(String, Option<String>)> {
        v.into_iter().map(|(n, d)| (n.to_string(), d)).collect()
    };
    assert_eq!(
        symbol_details(&lsp.document_symbols(&doc.uri)),
        pairs(vec![
            ("Listed targets", some("2 targets")),
            ("//go/pay:gen_x", some("Generated thing")),
            ("//go/pay:gen_y", None),
            ("//go/pay:test_run", some("Run test")),
            (
                "//go/pay:plain",
                some("target(name = \"plain\", driver = \"exec\")")
            ),
            (
                "target(name = n, driver = \"exec\", doc = \"Check \" + n)",
                some("2 targets")
            ),
            ("//go/pay:a", some("Check a")),
            ("//go/pay:b", some("Check b")),
        ])
    );

    // The buffer's doc, unsaved.
    let doc = lsp.change(&doc, &build.replace("Run test", "Run one test"));
    let details = symbol_details(&lsp.document_symbols(&doc.uri));
    assert!(
        details.contains(&("//go/pay:test_run".to_string(), some("Run one test"))),
        "{details:?}"
    );
}

/// The documentation of a completion item, as Markdown.
fn item_doc(item: &Value) -> String {
    match &item["documentation"] {
        Value::String(s) => s.clone(),
        other => other["value"].as_str().unwrap_or_default().to_string(),
    }
}

/// Address completion shows a target's doc title as the item's detail and
/// its whole doc as the documentation: another package's from the listing,
/// this buffer's own from the buffer. A target with no doc keeps `target`.
#[test]
fn lsp_completion_doc() {
    let mut lsp = Lsp::start();
    lsp.write(
        "lib/BUILD",
        "target(name = \"util\", driver = \"exec\")\ntarget(name = \"plain\", driver = \"exec\")\n",
    );
    lsp.attached
        .set_meta("lib", "util", meta("Util\n\nShared helpers.", &[]));
    let doc = lsp.open("BUILD", "x = [\"//lib:│\"]\n");
    let result = lsp.completion(&doc);
    let util = item(&result, "//lib:util");
    assert_eq!(util["detail"], "Util", "{util}");
    assert_eq!(item_doc(&util), "**Util**\n\nShared helpers.");
    let plain = item(&result, "//lib:plain");
    assert_eq!(plain["detail"], "target", "{plain}");
    assert_eq!(item_doc(&plain), "Target `//lib:plain`.");

    let doc = lsp.open(
        "app/BUILD",
        "target(name = \"x\", driver = \"exec\", doc = \"X marks\\n\\nthe spot.\")\ny = [\":│\"]\n",
    );
    let x = item(&lsp.completion(&doc), ":x");
    assert_eq!(x["detail"], "X marks", "{x}");
    assert_eq!(item_doc(&x), "**X marks**\n\nthe spot.");
}
