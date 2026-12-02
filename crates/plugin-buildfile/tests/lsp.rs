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
    reason = "a test harness: a bad index or an unexpected case is a failed test"
)]

use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::driver::{DriverField, DriverSchema};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, PluginFn, PluginFnDef,
};
use hplugin::lsp::LspEngine;
use hplugin::provider::Provider as _;
use hplugin::provider::{StateField, StateSchema};
use lsp_server::{Connection, Message, Notification, Request, RequestId};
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
    /// Package → its annotated targets' `heph.source` values, by address:
    /// what `file_actions` renders a file of that package against.
    sources: Mutex<std::collections::BTreeMap<String, Vec<(String, hcore::htvalue::Value)>>>,
    /// `package_entries` calls: each one a resolution of a file's package.
    action_calls: AtomicUsize,
    /// Directory → the package owning its files, where it is not the
    /// directory itself.
    owners: Mutex<std::collections::BTreeMap<String, String>>,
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

    /// Annotate `addr` (in `package`) with the `heph.source` value `source`.
    fn annotate(&self, package: &str, addr: &str, source: hcore::htvalue::Value) {
        self.sources
            .lock()
            .expect("listed lock")
            .entry(package.to_string())
            .or_default()
            .push((addr.to_string(), source));
    }

    /// `package`'s entries, as the engine reads them; `None` for a package
    /// with no annotated target.
    fn entries(&self, package: &str) -> Option<hannotations::actions::PackageEntries> {
        let sources = self.sources.lock().expect("listed lock");
        let targets = sources.get(package)?;
        Some(hannotations::actions::PackageEntries {
            package: package.to_string(),
            listed_facts: true,
            targets: targets
                .iter()
                .map(|(addr, v)| hannotations::actions::TargetEntries {
                    addr: addr.clone(),
                    entries: hannotations::schema::parse_source_entries(v)
                        .into_iter()
                        .map(|r| r.map_err(|e| format!("{e:#}")))
                        .collect(),
                })
                .collect(),
        })
    }

    fn action_calls(&self) -> usize {
        self.action_calls.load(Ordering::SeqCst)
    }

    /// Files in `dir` belong to `package`, an ancestor (a directory with no
    /// BUILD file of its own).
    fn own(&self, dir: &str, package: &str) {
        self.owners
            .lock()
            .expect("listed lock")
            .insert(dir.to_string(), package.to_string());
    }

    fn owner(&self, dir: &str) -> String {
        let owners = self.owners.lock().expect("listed lock");
        owners.get(dir).cloned().unwrap_or_else(|| dir.to_string())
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
            let mut open = gate.open.lock().expect("gate lock");
            while !*open {
                open = gate.cv.wait(open).expect("gate wait");
            }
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
    Arc::new(registry)
}

fn field(name: &str, ty: ParamType, doc: &str, required: bool) -> DriverField {
    DriverField {
        name: name.to_string(),
        ty,
        doc: doc.to_string(),
        required,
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
    /// As the engine locates a file: the path as written when it is
    /// lexically under the (canonical) root, else its canonical path (its
    /// directory's, for an unsaved buffer) under the root, so a file named
    /// through a link to the root is still found.
    fn locate_file(
        &self,
        path: &Path,
        _buffer_present: bool,
    ) -> anyhow::Result<hannotations::actions::LocatedFile> {
        let canon;
        let rel = match path.strip_prefix(&self.root) {
            Ok(rel) => rel,
            Err(_) => {
                canon = match path.canonicalize() {
                    Ok(c) => c,
                    Err(_) => path
                        .parent()
                        .ok_or_else(|| anyhow::anyhow!("not a file"))?
                        .canonicalize()?
                        .join(
                            path.file_name()
                                .ok_or_else(|| anyhow::anyhow!("not a file"))?,
                        ),
                };
                canon.strip_prefix(&self.root)?
            }
        };
        let rel = rel.to_str().ok_or_else(|| anyhow::anyhow!("not UTF-8"))?;
        Ok(hannotations::actions::LocatedFile {
            path: path.to_path_buf(),
            rel: rel.to_string(),
        })
    }
    /// The engine's resolver in miniature: the file's directory is its
    /// package, whose entries [`Listed::annotate`] set (or the package
    /// [`Listed::own`] names); the server renders them with the same pure
    /// `render` the engine calls. Counted: one call is one listing.
    fn package_entries(
        &self,
        rel: &str,
    ) -> anyhow::Result<Option<hannotations::actions::PackageEntries>> {
        self.listed.action_calls.fetch_add(1, Ordering::SeqCst);
        let dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
        let package = self.listed.owner(dir);
        if self.listed.fails(&package) {
            anyhow::bail!("provider `go` failed to list //{package}");
        }
        Ok(self.listed.entries(&package))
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
        let dir = tempfile::tempdir().expect("tempdir");
        // Canonical, so macOS `/var` vs `/private/var` never splits a path.
        let root = dir.path().canonicalize().expect("canonical root");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let listed = Arc::new(Listed::default());
        let engine: Arc<dyn LspEngine> = Arc::new(FakeEngine {
            root,
            registry: registry(),
            gate: gate.clone(),
            buildfile,
            listed: Arc::clone(&listed),
        });
        let (client, server_end) = Connection::memory();
        let handle = rt.handle().clone();
        let server = std::thread::spawn(move || {
            let _guard = handle.enter();
            plugin_buildfile::pluginbuildfile::lsp_run_with(server_end, engine, options)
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
            encoding: "utf-16".to_string(),
        }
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
    }

    /// Send a request and return its `result`, failing on an error response.
    fn request(&mut self, method: &str, params: Value) -> Value {
        match self.request_raw(method, params).response_result {
            Ok(result) => result,
            Err(e) => panic!("{method} answered with an error: {e:?}"),
        }
    }

    fn initialize_with(&mut self, capabilities: Value) -> Value {
        let root = self.root();
        let result = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": file_uri(&root),
                "workspaceFolders": [{"uri": file_uri(&root), "name": "ws"}],
                "capabilities": capabilities,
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
const TARGET_KEYS: [&str; 6] = [
    "annotations",
    "approval",
    "driver",
    "labels",
    "name",
    "transitive",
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
        vec![
            "annotations",
            "approval",
            "cmd",
            "env",
            "labels",
            "transitive",
            "workdir"
        ],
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
        vec![
            "annotations",
            "approval",
            "cmd",
            "env",
            "labels",
            "transitive",
            "workdir"
        ],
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

/// D16: an unknown `heph.*` annotation key and an unknown `heph.source` field
/// only warn at BUILD evaluation, but the LSP's diagnostics refuse both, on the
/// `annotations` value; a known entry and an opaque key are accepted.
#[test]
fn target_annotations_diagnostic_refuses_unknown_heph_names() {
    let text = "target(name = \"a\", driver = \"exec\", annotations = {\"heph.future\": 1})\n\
                target(name = \"b\", driver = \"exec\", annotations = {\"heph.source\": \
                {\"action\": \"test\", \"files\": [\"*.go\"], \"colour\": \"r\"}})\n\
                target(name = \"c\", driver = \"exec\", annotations = {\"team.owner\": \"x\", \
                \"heph.source\": {\"action\": \"test\", \"files\": [\"*.go\"]}})\n";
    let marks: Vec<(u64, String)> = annotation_diagnostics(false, text)
        .iter()
        .filter_map(|d| {
            let message = d["message"].as_str()?;
            if !message.contains("`annotations`") {
                return None;
            }
            Some((d["range"]["start"]["line"].as_u64()?, message.to_string()))
        })
        .collect();
    let lines: Vec<u64> = marks.iter().map(|(l, _)| *l).collect();
    assert_eq!(lines, [0, 1], "{marks:?}");
    assert!(marks[0].1.contains("heph.future"), "{marks:?}");
    assert!(marks[1].1.contains("colour"), "{marks:?}");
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
        json!({"package": "gen/x", "targets": ["//gen/x:a", "//gen/x:b"]})
    );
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
        json!({"package": "app", "targets": ["//app:gen", "//app:x"]})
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
// Target annotations: code lenses on any document, `heph/fileActions`.
// ---------------------------------------------------------------------------

/// A Go test file: `TestA` on line 2, `TestB` on line 4.
const GO_TEST: &str = "package p\n\nfunc TestA(t *testing.T) {}\n\nfunc TestB(t *testing.T) {}\n";

fn v_str(v: &str) -> hcore::htvalue::Value {
    hcore::htvalue::Value::String(v.to_string())
}

fn v_list(vs: &[&str]) -> hcore::htvalue::Value {
    hcore::htvalue::Value::List(vs.iter().map(|v| v_str(v)).collect())
}

fn v_map(kv: Vec<(&str, hcore::htvalue::Value)>) -> hcore::htvalue::Value {
    hcore::htvalue::Value::Map(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// A `heph.source` entry for Go tests: a file button and one per `Test…`.
fn go_test_source() -> hcore::htvalue::Value {
    v_map(vec![
        ("action", v_str("test")),
        ("files", v_list(&["*_test.go"])),
        ("scope", v_str("both")),
        ("args", v_list(&["{file}"])),
        (
            "symbols",
            v_map(vec![
                ("pattern", v_str(r"^func (Test\w+)\(")),
                ("args", v_list(&["-run", "^{symbol}$"])),
            ]),
        ),
    ])
}

impl Lsp {
    /// Write `rel` with `text` and open it as `language_id`, as an editor
    /// sends a document of that language.
    fn open_as(&mut self, rel: &str, language_id: &str, text: &str) -> Doc {
        self.write(rel, text);
        let uri = self.uri(rel);
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": language_id, "version": 1, "text": text,
            }}),
        );
        Doc {
            uri,
            text: text.to_string(),
            line: 0,
            character: 0,
            version: 1,
        }
    }

    fn code_lens(&mut self, uri: &str) -> Vec<Value> {
        let result = self.request(
            "textDocument/codeLens",
            json!({"textDocument": {"uri": uri}}),
        );
        result
            .as_array()
            .cloned()
            .expect("codeLens answers an array")
    }

    fn file_actions(&mut self, uri: &str) -> Value {
        self.request("heph/fileActions", json!({"uri": uri}))
    }
}

/// Each lens's line and the symbol it runs (`None` for a file lens).
fn lens_lines(lenses: &[Value]) -> Vec<(u64, Option<String>)> {
    lenses
        .iter()
        .map(|l| {
            let line = l["range"]["start"]["line"].as_u64().expect("lens line");
            let symbol = l["command"]["arguments"][1]["name"]
                .as_str()
                .map(str::to_string);
            (line, symbol)
        })
        .collect()
}

/// The lens an editor gets for a row (`symbol: None`) or one of its symbols:
/// command `heph.runAction`, its arguments the row (with `symbols: []`) and
/// the symbol.
fn expected_lens(row: &Value, symbol: Option<&Value>) -> Value {
    let mut arg = row.clone();
    arg["symbols"] = json!([]);
    let (line, title, arguments) = match symbol {
        None => (json!(0), row["label"].clone(), json!([arg])),
        Some(s) => (s["line"].clone(), s["label"].clone(), json!([arg, s])),
    };
    json!({
        "range": {
            "start": {"line": line, "character": 0},
            "end": {"line": line, "character": 0},
        },
        "command": {"title": title, "command": "heph.runAction", "arguments": arguments},
    })
}

/// A `.go` document gets one lens per file-level row at the top and one per
/// test function at its line, each running `heph.runAction` with the row as
/// `heph/fileActions` returns it (and the symbol, for a symbol lens).
#[test]
fn lsp_codelens_on_go_file() {
    let mut lsp = Lsp::new();
    let init = lsp.initialize();
    assert_eq!(
        init["capabilities"]["codeLensProvider"],
        json!({"resolveProvider": false})
    );
    lsp.listed
        .annotate("go/pkg", "//go/pkg:test", go_test_source());
    let doc = lsp.open_as("go/pkg/a_test.go", "go", GO_TEST);

    let lenses = lsp.code_lens(&doc.uri);
    let actions = lsp.file_actions(&doc.uri);
    let rows = actions["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{actions}");
    let row = &rows[0];
    let symbols = row["symbols"].as_array().expect("symbols");
    assert_eq!(
        symbols
            .iter()
            .map(|s| (s["name"].clone(), s["line"].clone()))
            .collect::<Vec<_>>(),
        [(json!("TestA"), json!(2)), (json!("TestB"), json!(4))]
    );
    assert!(
        symbols[0]["command"]
            .as_array()
            .expect("argv")
            .contains(&json!("^TestA$")),
        "{}",
        symbols[0]
    );
    let lenses: Vec<Value> = lenses
        .into_iter()
        .map(|l| json!({"range": l["range"], "command": l["command"]}))
        .collect();
    assert_eq!(
        lenses,
        [
            expected_lens(row, None),
            expected_lens(row, Some(&symbols[0])),
            expected_lens(row, Some(&symbols[1])),
        ]
    );
}

/// The lenses follow the open buffer, not the file on disk: a test typed but
/// not saved gets a lens, one deleted but not saved loses it, and the rows
/// say `source: "buffer"` while the file is open.
#[test]
fn lsp_codelens_reads_the_buffer() {
    let mut lsp = Lsp::start();
    lsp.listed
        .annotate("go/pkg", "//go/pkg:test", go_test_source());
    let one = "package p\n\nfunc TestA(t *testing.T) {}\n";
    let doc = lsp.open_as("go/pkg/a_test.go", "go", one);
    assert_eq!(
        lens_lines(&lsp.code_lens(&doc.uri)),
        [(0, None), (2, Some("TestA".to_string()))]
    );

    let doc = lsp.change(&doc, GO_TEST);
    assert_eq!(
        lens_lines(&lsp.code_lens(&doc.uri)),
        [
            (0, None),
            (2, Some("TestA".to_string())),
            (4, Some("TestB".to_string()))
        ]
    );

    let doc = lsp.change(&doc, "package p\n\nfunc TestB(t *testing.T) {}\n");
    assert_eq!(
        lens_lines(&lsp.code_lens(&doc.uri)),
        [(0, None), (2, Some("TestB".to_string()))]
    );
    assert_eq!(lsp.file_actions(&doc.uri)["rows"][0]["source"], "buffer");

    // Closed, the file on disk answers: it still holds `TestA` only.
    lsp.close(&doc);
    let on_disk = lsp.file_actions(&doc.uri);
    assert_eq!(on_disk["rows"][0]["source"], "disk");
    assert_eq!(on_disk["rows"][0]["symbols"][0]["name"], "TestA");
}

/// A `.go` or `.ts` document is kept for the lenses' scan only: never
/// parsed or evaluated as Starlark, no diagnostic published for it, and no
/// Starlark answer on it. A BUILD file opened beside it still is.
#[test]
fn lsp_non_build_document_not_evaluated() {
    let mut lsp = Lsp::start();
    let go = lsp.open_as(
        "go/pkg/main.go",
        "go",
        "package main\n\nfunc main() {\n\tx := 1 +\n}\n",
    );
    let ts = lsp.open_as("web/a.ts", "typescript", "const x: number = ;\n");
    let go = lsp.change(&go, "package main\n\nfunc main() { y := }\n");
    let build = lsp.open("lib/BUILD", "target(name = \"a\")\n");
    lsp.barrier();

    assert_eq!(
        lsp.request("heph/documents", Value::Null),
        json!({"documents": 1, "parses": 1, "indexes": 1}),
        "only the BUILD file is parsed and indexed"
    );
    assert!(
        lsp.last_diagnostics(&build).is_some(),
        "the BUILD file is diagnosed"
    );
    let formatting = |doc: &Doc| {
        json!({
            "textDocument": {"uri": doc.uri},
            "options": {"tabSize": 4, "insertSpaces": true},
        })
    };
    for doc in [&go, &ts] {
        assert_eq!(lsp.last_diagnostics(doc), None, "{} is diagnosed", doc.uri);
        assert_eq!(lsp.hover(doc), Value::Null, "{}", doc.uri);
        assert_eq!(lsp.completion(doc), Value::Null, "{}", doc.uri);
        assert_eq!(lsp.definition(doc), Value::Null, "{}", doc.uri);
        assert_eq!(lsp.document_symbols(&doc.uri), json!([]), "{}", doc.uri);
        assert_eq!(
            lsp.request("textDocument/formatting", formatting(doc)),
            Value::Null,
            "{}",
            doc.uri
        );
        // Served all the same: no annotated target, so no lens.
        assert_eq!(lsp.code_lens(&doc.uri), Vec::<Value>::new());
    }

    // Closing one clears nothing it never published.
    lsp.close(&go);
    lsp.barrier();
    assert_eq!(lsp.last_diagnostics(&go), None);
}

/// `heph/fileActions` answers what `heph inspect file --json` prints for
/// the file on disk, every row field present; a file no annotated package
/// holds is a `skipped` entry, not an error; and the request's
/// `workDoneToken` carries the progress.
#[test]
fn lsp_file_actions_request() {
    let mut lsp = Lsp::start();
    lsp.listed
        .annotate("go/pkg", "//go/pkg:test", go_test_source());
    let path = lsp.write("go/pkg/a_test.go", GO_TEST);
    let uri = lsp.uri("go/pkg/a_test.go");

    let got = lsp.request(
        "heph/fileActions",
        json!({"uri": uri, "workDoneToken": "tok-fa"}),
    );
    assert_eq!(progress_kinds(&lsp), begin_end(json!("tok-fa")));
    let root = lsp.root();
    let want = hannotations::actions::render(
        &hannotations::actions::FileRef {
            workspace: root.to_str().expect("utf-8 root"),
            path: "go/pkg/a_test.go",
        },
        lsp.listed.entries("go/pkg").as_ref(),
        hannotations::actions::Text::Disk(&path),
    )
    .expect("render");
    assert_eq!(got, serde_json::to_value(&want).expect("json"));
    let row = got["rows"][0].as_object().expect("a row");
    let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "action",
            "addr",
            "command",
            "command_text",
            "debug",
            "env",
            "label",
            "port_slots",
            "scope",
            "source",
            "symbols",
            "truncated"
        ]
    );
    assert_eq!(row["env"], json!({}));
    assert_eq!(row["debug"], Value::Null);
    assert_eq!(got["skipped"], json!([]));

    lsp.write("other/x.go", "package x\n");
    let other = lsp.uri("other/x.go");
    assert_eq!(
        lsp.file_actions(&other),
        json!({"rows": [], "skipped": [{"reason": "no_package", "path": "other/x.go"}]})
    );
}

/// `heph/fileActions` refuses as `heph/packageTargets` does: the caller's
/// mistakes are `InvalidParams`, naming which; an engine failure is
/// `RequestFailed`, never empty rows.
#[test]
fn lsp_file_actions_request_errors() {
    let mut lsp = Lsp::start();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let outside_file = elsewhere
        .path()
        .canonicalize()
        .expect("canonical")
        .join("x.go");
    std::fs::write(&outside_file, "package x\n").expect("write");
    // A link inside the root to a file outside it is outside.
    std::os::unix::fs::symlink(&outside_file, lsp.root().join("link.go")).expect("symlink");
    std::fs::create_dir_all(lsp.root().join("a/dir")).expect("mkdir");
    for (uri, says) in [
        (file_uri(&outside_file), "outside the heph root"),
        (lsp.uri("link.go"), "outside the heph root"),
        ("untitled:Untitled-1".to_string(), "not a local `file:` URI"),
        (lsp.uri("no/such.go"), "cannot be read"),
        (lsp.uri("a/dir"), "a directory, not a file"),
    ] {
        let err = lsp
            .request_raw("heph/fileActions", json!({"uri": uri}))
            .response_result
            .expect_err(&uri);
        assert_eq!(err.code, INVALID_PARAMS, "{uri}: {err:?}");
        assert!(err.message.contains(says), "{uri}: {}", err.message);
    }
    assert_eq!(
        lsp.listed.action_calls(),
        0,
        "a refused URI reaches no engine"
    );

    lsp.listed
        .failing
        .lock()
        .expect("listed lock")
        .push("go/bad".to_string());
    lsp.write("go/bad/x.go", "package x\n");
    let bad = lsp.uri("go/bad/x.go");
    let err = lsp
        .request_raw("heph/fileActions", json!({"uri": bad}))
        .response_result
        .expect_err("a failed resolution");
    assert_eq!(err.code, REQUEST_FAILED, "{err:?}");
    assert!(
        err.message
            .contains("provider `go` failed to list //go/bad"),
        "{}",
        err.message
    );
    // A lens request on the same file answers none rather than an error.
    let doc = lsp.open_as("go/bad/x.go", "go", "package x\n");
    assert_eq!(lsp.code_lens(&doc.uri), Vec::<Value>::new());
}

/// A `file://` URI is percent-decoded: `%20` is a space and `%23` a `#`,
/// and the file they spell resolves, in `heph/fileActions` and the lenses.
#[test]
fn lsp_file_uri_is_percent_decoded() {
    let mut lsp = Lsp::start();
    lsp.listed.annotate(
        "my dir",
        "//my dir:t",
        v_map(vec![
            ("action", v_str("run")),
            ("files", v_list(&["*.go"])),
            ("args", v_list(&["{file}"])),
        ]),
    );
    lsp.write("my dir/a#b.go", "package p\n");
    let uri = lsp.uri("my dir/a#b.go");
    assert!(uri.contains("my%20dir/a%23b.go"), "{uri}");

    let actions = lsp.file_actions(&uri);
    assert_eq!(actions["rows"][0]["addr"], "//my dir:t", "{actions}");
    assert_eq!(
        actions["rows"][0]["command"]
            .as_array()
            .and_then(|a| a.last())
            .cloned(),
        Some(json!("a#b.go"))
    );

    let doc = lsp.open_as("my dir/a#b.go", "go", "package p\n");
    assert_eq!(lens_lines(&lsp.code_lens(&doc.uri)), [(0, None)]);
}

/// A document outside the root gets no lens, and the engine is not asked.
#[test]
fn lsp_codelens_outside_the_root_is_empty() {
    let mut lsp = Lsp::start();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let path = elsewhere
        .path()
        .canonicalize()
        .expect("canonical")
        .join("x.go");
    std::fs::write(&path, "package x\n").expect("write");
    assert_eq!(lsp.code_lens(&file_uri(&path)), Vec::<Value>::new());
    assert_eq!(lsp.listed.action_calls(), 0);
}

// ---------------------------------------------------------------------------
// The code lenses' per-package entries cache (D14).
// ---------------------------------------------------------------------------

/// A clock the test moves by hand, for the 60 s backstop.
#[derive(Clone, Default)]
struct TestClock(Arc<std::sync::atomic::AtomicU64>);

impl TestClock {
    fn clock(&self) -> plugin_buildfile::pluginbuildfile::LspClock {
        let base = std::time::Instant::now();
        let secs = Arc::clone(&self.0);
        plugin_buildfile::pluginbuildfile::LspClock::new(move || {
            base + Duration::from_secs(secs.load(Ordering::SeqCst))
        })
    }

    fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

/// A client that registers file watchers and takes lens refreshes.
fn watching_client() -> Value {
    json!({"workspace": {
        "didChangeWatchedFiles": {"dynamicRegistration": true},
        "codeLens": {"refreshSupport": true},
    }})
}

impl Lsp {
    /// A server reading `clock`; not yet initialized.
    fn with_clock(clock: &TestClock) -> Lsp {
        Lsp::with(
            None,
            plugin_buildfile::pluginbuildfile::LspRunOptions {
                clock: clock.clock(),
                ..plugin_buildfile::pluginbuildfile::LspRunOptions::default()
            },
        )
    }

    /// `didSave` of `rel`, open or not.
    fn save(&self, rel: &str) {
        self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": self.uri(rel)}}),
        );
    }

    /// `didChangeWatchedFiles`: `rel` changed on disk.
    fn watched(&self, rel: &str) {
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes": [{"uri": self.uri(rel), "type": 2}]}),
        );
    }

    /// The server requests of `method` received since the last call, once
    /// every notification sent before has been handled.
    fn take_requests(&mut self, method: &str) -> Vec<Request> {
        self.barrier();
        let (taken, kept) = std::mem::take(&mut self.server_requests)
            .into_iter()
            .partition(|r| r.method == method);
        self.server_requests = kept;
        taken
    }

    fn refreshes(&mut self) -> usize {
        self.take_requests("workspace/codeLens/refresh").len()
    }

    /// How many packages' entries the server caches.
    fn cached_entries(&mut self) -> u64 {
        self.request("heph/cachedEntries", Value::Null)["packages"]
            .as_u64()
            .expect("a count")
    }

    /// Write `rel` and ask for its lenses (from disk: it is not opened).
    fn lens_on(&mut self, rel: &str) -> Vec<Value> {
        self.write(rel, GO_TEST);
        let uri = self.uri(rel);
        self.code_lens(&uri)
    }
}

/// I3, D14: repeated lens requests on an unchanged package resolve it once,
/// `heph/fileActions` included; a new buffer version re-scans (the new test
/// gets its lens) without resolving again; another file in the package, or
/// in a directory it was already resolved for, is answered from the cache.
#[test]
fn lsp_codelens_repeat_requests_do_not_relist() {
    let mut lsp = Lsp::start();
    lsp.listed
        .annotate("go/pkg", "//go/pkg:test", go_test_source());
    lsp.listed.own("go/pkg/sub", "go/pkg");
    let one = "package p\n\nfunc TestA(t *testing.T) {}\n";
    let doc = lsp.open_as("go/pkg/a_test.go", "go", one);

    for _ in 0..3 {
        assert_eq!(
            lens_lines(&lsp.code_lens(&doc.uri)),
            [(0, None), (2, Some("TestA".to_string()))]
        );
    }
    lsp.file_actions(&doc.uri);
    assert_eq!(
        lsp.listed.action_calls(),
        1,
        "one resolution for the package"
    );

    let doc = lsp.change(&doc, GO_TEST);
    assert_eq!(
        lens_lines(&lsp.code_lens(&doc.uri)),
        [
            (0, None),
            (2, Some("TestA".to_string())),
            (4, Some("TestB".to_string()))
        ],
        "the new buffer version is scanned"
    );
    assert_eq!(lsp.listed.action_calls(), 1, "and not resolved again");

    assert_eq!(lsp.lens_on("go/pkg/b_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 1, "a sibling file: cached");

    // A directory the package owns but no request named yet: its owner is
    // found by a walk once, then cached with the package. (`*_test.go`
    // matches no file below the package's own directory: no lens there.)
    lsp.lens_on("go/pkg/sub/c_test.go");
    assert_eq!(lsp.listed.action_calls(), 2);
    lsp.lens_on("go/pkg/sub/d_test.go");
    assert_eq!(lsp.lens_on("go/pkg/e_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 2);
    assert_eq!(lsp.cached_entries(), 1);
}

/// D14: the server registers watchers for the BUILD files, `.star` files,
/// the workspace config and the Go module files. A save of an ordinary file
/// drops only its own package's entries; a save or a watched change of any
/// of the watched kinds drops every package's. Each drop sends
/// `workspace/codeLens/refresh`, and the next request resolves again.
#[test]
fn lsp_codelens_cache_invalidation() {
    let mut lsp = Lsp::new();
    lsp.initialize_with(watching_client());
    let registrations = lsp.take_requests("client/registerCapability");
    assert_eq!(registrations.len(), 1, "{registrations:?}");
    let registration = &registrations[0].params["registrations"][0];
    assert_eq!(registration["method"], "workspace/didChangeWatchedFiles");
    let globs: Vec<&str> = registration["registerOptions"]["watchers"]
        .as_array()
        .expect("watchers")
        .iter()
        .map(|w| w["globPattern"].as_str().expect("a string glob"))
        .collect();
    for glob in [
        "**/BUILD",
        "**/*.star",
        "**/.hephconfig",
        "**/go.mod",
        "**/go.sum",
        "**/go.work",
    ] {
        assert!(globs.contains(&glob), "{glob} not watched: {globs:?}");
    }

    lsp.listed.annotate("a", "//a:test", go_test_source());
    lsp.listed.annotate("b", "//b:test", go_test_source());
    lsp.lens_on("a/x_test.go");
    lsp.lens_on("b/y_test.go");
    assert_eq!(lsp.listed.action_calls(), 2);

    // An ordinary file of `a`: `a` only.
    lsp.save("a/other.go");
    assert_eq!(lsp.refreshes(), 1);
    assert_eq!(lsp.lens_on("b/y_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 2, "`b` kept");
    assert_eq!(lsp.lens_on("a/x_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 3, "`a` resolved again");

    // A file of a package nothing cached: nothing to drop, no refresh.
    lsp.save("c/z.go");
    assert_eq!(lsp.refreshes(), 0);
    lsp.lens_on("a/x_test.go");
    lsp.lens_on("b/y_test.go");
    assert_eq!(lsp.listed.action_calls(), 3);

    let save: fn(&Lsp, &str) = Lsp::save;
    let watched: fn(&Lsp, &str) = Lsp::watched;
    for rel in [
        "lib/BUILD",
        "BUILD",
        "x/defs.star",
        ".hephconfig",
        "go.mod",
        "tools/go.sum",
        "go.work",
    ] {
        for (how, change) in [("save", save), ("watched", watched)] {
            let before = lsp.listed.action_calls();
            change(&lsp, rel);
            assert_eq!(lsp.refreshes(), 1, "{how} {rel}");
            assert_eq!(
                lsp.cached_entries(),
                0,
                "{how} {rel}: every package dropped"
            );
            lsp.lens_on("a/x_test.go");
            lsp.lens_on("b/y_test.go");
            assert_eq!(lsp.listed.action_calls(), before + 2, "{how} {rel}");
        }
    }
}

/// D14 under a workspace folder that is a symlink to the root: the editor
/// names every file through the link, and a change to one, saved or
/// watched, drops the entries cached for the directory the engine located
/// the file in. (The drop once keyed the path as written against the root,
/// found no directory, and left the lenses stale.)
#[test]
fn lsp_codelens_symlinked_workspace_folder() {
    let mut lsp = Lsp::new();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let link = elsewhere
        .path()
        .canonicalize()
        .expect("canonical")
        .join("ws");
    std::os::unix::fs::symlink(lsp.root(), &link).expect("symlink");
    lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": file_uri(&link),
            "workspaceFolders": [{"uri": file_uri(&link), "name": "ws"}],
            "capabilities": watching_client(),
        }),
    );
    lsp.notify("initialized", json!({}));
    lsp.listed.annotate("a", "//a:test", go_test_source());
    lsp.write("a/x_test.go", GO_TEST);
    let lens_uri = file_uri(&link.join("a/x_test.go"));
    assert_eq!(lsp.code_lens(&lens_uri).len(), 3);
    assert_eq!(lsp.listed.action_calls(), 1);

    let other = file_uri(&link.join("a/other.go"));
    lsp.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": other}}),
    );
    assert_eq!(lsp.refreshes(), 1, "the save through the link dropped `a`");
    assert_eq!(lsp.code_lens(&lens_uri).len(), 3);
    assert_eq!(lsp.listed.action_calls(), 2, "`a` resolved again");

    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": other, "type": 2}]}),
    );
    assert_eq!(lsp.refreshes(), 1, "the watched change dropped `a`");
    assert_eq!(lsp.code_lens(&lens_uri).len(), 3);
    assert_eq!(lsp.listed.action_calls(), 3);
}

/// D14: a file no package owns is cached as unowned, per directory, so
/// repeated lens requests on it resolve once. A change in that directory or
/// above it drops the answer (a new package there could own it); a change
/// beside it does not.
#[test]
fn lsp_codelens_unowned_file_is_cached() {
    let mut lsp = Lsp::new();
    lsp.initialize_with(watching_client());
    for _ in 0..3 {
        assert!(lsp.lens_on("loose/x_test.go").is_empty());
    }
    assert!(lsp.lens_on("loose/y_test.go").is_empty());
    assert_eq!(lsp.listed.action_calls(), 1, "one resolution per directory");

    lsp.save("other/z.go");
    assert_eq!(lsp.refreshes(), 0, "a change beside it keeps it");
    lsp.lens_on("loose/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 1);

    lsp.save("loose/z.go");
    assert_eq!(lsp.refreshes(), 1, "a change in its directory drops it");
    lsp.lens_on("loose/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 2);

    lsp.save("top.go");
    assert_eq!(lsp.refreshes(), 1, "a change above it drops it");
    lsp.listed
        .annotate("loose", "//loose:test", go_test_source());
    assert_eq!(lsp.lens_on("loose/x_test.go").len(), 3, "now owned");
    assert_eq!(lsp.listed.action_calls(), 3);
}

/// D14: a failed resolution is cached too, so repeated lens requests on a
/// failing package resolve once. It is tried again 10 s after it failed, or
/// at once after any change on disk; `heph/fileActions` answers the cached
/// failure as it answered the first.
#[test]
fn lsp_codelens_failed_resolution_is_cached() {
    let clock = TestClock::default();
    let mut lsp = Lsp::with_clock(&clock);
    lsp.initialize_with(watching_client());
    lsp.listed
        .failing
        .lock()
        .expect("listed lock")
        .push("bad".to_string());
    for _ in 0..3 {
        assert!(lsp.lens_on("bad/x_test.go").is_empty());
    }
    let err = lsp
        .request_raw("heph/fileActions", json!({"uri": lsp.uri("bad/x_test.go")}))
        .response_result
        .expect_err("the cached failure");
    assert_eq!(err.code, REQUEST_FAILED, "{err:?}");
    assert!(
        err.message.contains("provider `go` failed to list //bad"),
        "{}",
        err.message
    );
    assert_eq!(lsp.listed.action_calls(), 1, "one resolution");

    clock.advance(9);
    lsp.lens_on("bad/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 1, "9 s: still the failure");
    clock.advance(1);
    lsp.lens_on("bad/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 2, "10 s: tried again");

    lsp.listed.failing.lock().expect("listed lock").clear();
    lsp.listed.annotate("bad", "//bad:test", go_test_source());
    lsp.save("elsewhere/z.go");
    assert_eq!(lsp.refreshes(), 1, "any change drops a failure");
    assert_eq!(lsp.lens_on("bad/x_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 3);
}

/// D14: a client that cannot register watchers re-resolves an entry 60 s
/// after it was resolved, on the next request; a watching client's entries
/// do not expire. Read off an injected clock, so nothing sleeps.
#[test]
fn lsp_codelens_client_without_file_watching() {
    let clock = TestClock::default();
    let mut lsp = Lsp::with_clock(&clock);
    lsp.initialize();
    assert!(
        lsp.take_requests("client/registerCapability").is_empty(),
        "no watcher registered with a client that cannot"
    );
    lsp.listed.annotate("a", "//a:test", go_test_source());
    lsp.lens_on("a/x_test.go");
    clock.advance(59);
    lsp.lens_on("a/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 1, "59 s: still fresh");
    clock.advance(1);
    assert_eq!(lsp.lens_on("a/x_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), 2, "60 s: resolved again");
    lsp.lens_on("a/x_test.go");
    assert_eq!(lsp.listed.action_calls(), 2, "the new entry is fresh");
    assert_eq!(lsp.refreshes(), 0, "an expiry is lazy: nothing is sent");

    let clock = TestClock::default();
    let mut lsp = Lsp::with_clock(&clock);
    lsp.initialize_with(watching_client());
    lsp.listed.annotate("a", "//a:test", go_test_source());
    lsp.lens_on("a/x_test.go");
    clock.advance(3600);
    lsp.lens_on("a/x_test.go");
    assert_eq!(
        lsp.listed.action_calls(),
        1,
        "a watching client's entry lives on"
    );
}

/// O15: the cache holds at most 256 packages; one more evicts the least
/// recently used, not the oldest resolved.
#[test]
fn lsp_listing_cache_bounded() {
    const CAP: usize = 256;
    let mut lsp = Lsp::start();
    for i in 0..=CAP {
        lsp.listed
            .annotate(&format!("p{i}"), &format!("//p{i}:test"), go_test_source());
    }
    for i in 0..CAP {
        lsp.lens_on(&format!("p{i}/x_test.go"));
    }
    assert_eq!(lsp.cached_entries(), CAP as u64);
    // `p0` used again: `p1` is now the least recently used.
    lsp.lens_on("p0/x_test.go");
    assert_eq!(lsp.listed.action_calls(), CAP);

    lsp.lens_on(&format!("p{CAP}/x_test.go"));
    assert_eq!(lsp.listed.action_calls(), CAP + 1);
    assert_eq!(lsp.cached_entries(), CAP as u64, "never more than the cap");

    lsp.lens_on("p0/x_test.go");
    assert_eq!(lsp.listed.action_calls(), CAP + 1, "`p0` kept");
    assert_eq!(lsp.lens_on("p1/x_test.go").len(), 3);
    assert_eq!(lsp.listed.action_calls(), CAP + 2, "`p1` evicted");
    assert_eq!(lsp.cached_entries(), CAP as u64);
}
