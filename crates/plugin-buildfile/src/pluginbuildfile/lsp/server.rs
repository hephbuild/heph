//! The BUILD-file language server's loop, on `lsp-server`.
//!
//! heph answers `initialize` itself (capabilities declared once, the position
//! encoding negotiated from the client's list), keeps the open documents, and
//! routes each request through the site resolver ([`super::site`]) to the
//! handler table ([`super::handlers`]). The stock answer, where the merge
//! policy passes it through, comes from the vendored analysis modules
//! in-process.
//!
//! One thread handles every message in order. The token array is rebuilt
//! synchronously while a `didChange` is handled, before the next message is
//! read, so a request queued behind an edit always sees that edit's text.

use super::context::HephLspContext;
use super::entries::{BACKSTOP, Clock};
use super::handlers::{self, Ctx, Merge, Registry};
use super::index::SharedState;
use super::lex::{self, Tokens};
use super::listing::Freshness;
use super::position::{self, Encoding};
use super::site::{self, AstState, Resolution, Site};
use super::symbols;
use hannotations::actions::{FileActions, Row};
use hplugin::lsp::LspEngine;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CodeLens, CodeLensParams, CompletionItem, CompletionOptions, CompletionParams,
    CompletionResponse, CompletionTriggerKind, Diagnostic, DiagnosticSeverity,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DocumentSymbolParams, GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents,
    HoverParams, InitializeParams, LocationLink, MarkedString, MarkupContent, MarkupKind, OneOf,
    Position, PublishDiagnosticsParams, Range, ServerCapabilities, ServerInfo, Uri,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use vendored_starlark_lsp::server::{Backend, LspServerSettings, LspUri};
use vendored_starlark_lsp::uri::uri_to_file_path;

/// The completion trigger characters heph declares (D7): `.` for namespace
/// members, quotes for string values, `/` and `:` for addresses.
const TRIGGER_CHARACTERS: [&str; 5] = [".", "\"", "'", "/", ":"];

/// Knobs for [`run_with`]; [`Default`] is what `heph tool build-lsp` uses.
#[derive(Clone, Debug)]
pub struct RunOptions {
    /// How long `initialize` waits for the driver/provider registry snapshot
    /// before answering anyway; until it lands, heph answers with the stock
    /// results and `reason: providers_loading`.
    pub registry_wait: Duration,
    /// How long an engine listing (a package's targets, a directory's
    /// packages) is reused before the engine is asked again. A save in the
    /// package drops it sooner.
    pub listing_ttl: Duration,
    /// What the code lenses' entries cache reads the time from, for the
    /// 60 s backstop of a client that cannot watch files.
    pub clock: Clock,
}

impl Default for RunOptions {
    fn default() -> RunOptions {
        RunOptions {
            registry_wait: Duration::from_secs(5),
            listing_ttl: super::listing::LISTING_TTL,
            clock: Clock::default(),
        }
    }
}

/// The files that shape targets in many packages at once, as the
/// `didChangeWatchedFiles` globs heph registers besides the BUILD-file
/// patterns: a change to one drops every package's lens entries (D14).
const WATCHED_GLOBS: [&str; 9] = [
    "**/*.star",
    "**/*.bzl",
    "**/.hephconfig",
    "**/*.hephconfig",
    "**/.hephconfig2",
    "**/*.hephconfig2",
    "**/go.mod",
    "**/go.sum",
    "**/go.work",
];

/// The id of heph's `didChangeWatchedFiles` registration.
const WATCHERS_REGISTRATION_ID: &str = "heph/watchers";

/// One open document: its text and everything derived from it, freed on
/// `didClose`.
struct Document {
    /// The URI as the client sent it: what its diagnostics are published to.
    uri: Uri,
    text: String,
    version: i32,
    tokens: Arc<Tokens>,
    /// The version of the last text that parsed, if any did.
    ast_version: Option<i32>,
    /// Outside the bound repo: stock answers only, `reason: outside_root`.
    outside_root: bool,
}

impl Document {
    fn ast_state(&self) -> AstState {
        match self.ast_version {
            Some(v) if v == self.version => AstState::Current,
            Some(v) => AstState::Stale {
                behind: self.version - v,
            },
            None => AstState::Absent,
        }
    }
}

/// What an open document is. The server accepts any document, for its code
/// lenses, but evaluates only Starlark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocKind {
    /// A BUILD file or a `.star` file: lexed, parsed, evaluated, diagnosed.
    Starlark,
    /// Any other file (`.go`, `.ts`, …): its text is kept for the code
    /// lenses' symbol scan and nothing else. Never evaluated, never
    /// diagnosed, and no site request answers on it.
    Other,
}

/// The `languageId` editors send for Starlark.
const STARLARK_LANGUAGE_ID: &str = "starlark";

/// The extensions of a Starlark file that is not a BUILD file.
const STARLARK_EXTENSIONS: [&str; 2] = ["star", "bzl"];

/// An open document that is not Starlark: only its text, for the code
/// lenses' symbol scan.
struct Buffer {
    text: String,
}

/// The command a code lens runs. A client contract: see `docs/LSP.md`,
/// "Code lenses".
const RUN_ACTION_COMMAND: &str = "heph.runAction";

/// The registry snapshot, loading on its own thread.
enum RegistryState {
    Loading(Receiver<Registry>),
    Ready(Arc<Registry>),
    /// The snapshot thread died; stock answers only.
    Failed,
}

struct Server<'a> {
    connection: &'a Connection,
    backend: Backend<HephLspContext>,
    shared: Arc<SharedState>,
    encoding: Encoding,
    init: InitializeParams,
    /// The repo the engine was bound to; a document outside it gets the stock
    /// answers only.
    root: Root,
    /// The open Starlark documents.
    documents: HashMap<LspUri, Document>,
    /// The open documents of every other kind ([`DocKind::Other`]).
    buffers: HashMap<LspUri, Buffer>,
    registry: RegistryState,
    shutting_down: bool,
    /// The client registers file watchers dynamically
    /// (`workspace.didChangeWatchedFiles.dynamicRegistration`): heph
    /// registers its globs on `initialized`, and the lens entries never
    /// expire.
    watch_files: bool,
    /// The client takes `workspace/codeLens/refresh`.
    refresh_lenses: bool,
    /// The next id of a request heph sends the client.
    next_request: u64,
}

/// The engine's root, as given and canonical (an editor may spell a path
/// either way, `/var` against `/private/var` on macOS).
struct Root {
    path: std::path::PathBuf,
    canonical: Option<std::path::PathBuf>,
}

impl Root {
    fn new(path: &std::path::Path) -> Root {
        Root {
            path: path.to_path_buf(),
            canonical: path.canonicalize().ok(),
        }
    }

    fn contains(&self, p: &std::path::Path) -> bool {
        p.starts_with(&self.path)
            || self.canonical.as_ref().is_some_and(|c| p.starts_with(c))
            || p.canonicalize()
                .is_ok_and(|pc| self.canonical.as_ref().is_some_and(|c| pc.starts_with(c)))
    }

    /// The directory holding `p`, relative to the root as given or as
    /// canonical, `/`-separated (`""` the root itself); `None` outside it.
    fn rel_dir(&self, p: &std::path::Path) -> Option<String> {
        let dir = p.parent()?;
        let rel = dir.strip_prefix(&self.path).ok().or_else(|| {
            self.canonical
                .as_ref()
                .and_then(|c| dir.strip_prefix(c).ok())
        })?;
        Some(rel.to_str()?.to_string())
    }

    /// Whether `p`, symlinks resolved, lies inside the root: a symlink out of
    /// it is outside, as `heph inspect file` decides. A file that does not
    /// exist (an unsaved buffer) is judged by its directory.
    fn holds_resolved(&self, p: &std::path::Path) -> bool {
        let Some(root) = &self.canonical else {
            return false;
        };
        let resolved = p.canonicalize().ok().or_else(|| {
            let dir = p.parent()?.canonicalize().ok()?;
            Some(dir.join(p.file_name()?))
        });
        resolved.is_some_and(|r| r.starts_with(root))
    }
}

/// Serve on `connection` until `exit`, or until the client hangs up.
pub(crate) fn run(connection: Connection, engine: Arc<dyn LspEngine>) -> anyhow::Result<()> {
    run_with(connection, engine, RunOptions::default())
}

/// [`run`] with explicit [`RunOptions`].
pub fn run_with(
    connection: Connection,
    engine: Arc<dyn LspEngine>,
    options: RunOptions,
) -> anyhow::Result<()> {
    // The registry is read once per server start, off the loop's thread.
    let (tx, rx) = std::sync::mpsc::channel();
    let snapshot_engine = Arc::clone(&engine);
    std::thread::spawn(move || {
        // The receiver may be gone if the client already left.
        let _sent = tx.send(Registry::snapshot(&*snapshot_engine));
    });

    let Some((id, params)) = await_initialize(&connection) else {
        return Ok(());
    };
    // One workspace for now: the first folder the editor sends (or its
    // `rootUri`), which must lie in the repo the engine was bound to.
    let folders: Vec<std::path::PathBuf> = match params.get("workspaceFolders") {
        Some(Value::Array(folders)) => folders
            .iter()
            .filter_map(|f| f.get("uri")?.as_str()?.parse::<Uri>().ok())
            .filter_map(|u| uri_to_file_path(&u))
            .collect(),
        _ => params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Uri>().ok())
            .and_then(|u| uri_to_file_path(&u))
            .into_iter()
            .collect(),
    };
    let root = Root::new(engine.root());
    if let Some(first) = folders.first()
        && !root.contains(first)
    {
        let message = format!(
            "workspace folder {} is outside the heph repo at {}",
            first.display(),
            root.path.display()
        );
        send(
            &connection,
            Response::new_err(id, ErrorCode::InvalidParams as i32, message.clone()),
        );
        return Err(anyhow::anyhow!(message));
    }
    let init: InitializeParams = match serde_json::from_value(params) {
        Ok(init) => init,
        Err(e) => {
            send(
                &connection,
                Response::new_err(
                    id,
                    ErrorCode::InvalidParams as i32,
                    format!("invalid initialize params: {e}"),
                ),
            );
            return Err(anyhow::anyhow!("invalid initialize params: {e}"));
        }
    };
    let encoding = Encoding::negotiate(
        init.capabilities
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.as_deref()),
    );
    let registry = match rx.recv_timeout(options.registry_wait) {
        Ok(r) => RegistryState::Ready(Arc::new(r)),
        Err(RecvTimeoutError::Timeout) => RegistryState::Loading(rx),
        Err(RecvTimeoutError::Disconnected) => RegistryState::Failed,
    };
    let create_progress = init
        .capabilities
        .window
        .as_ref()
        .and_then(|w| w.work_done_progress)
        .unwrap_or(false);
    let progress_sender = connection.sender.clone();
    let progress = super::listing::Progress::new(
        // The client hung up: the loop sees the closed channel next.
        move |msg| {
            let _sent = progress_sender.send(msg);
        },
        create_progress,
    );
    let workspace_caps = init.capabilities.workspace.as_ref();
    let watch_files = workspace_caps
        .and_then(|w| w.did_change_watched_files.as_ref())
        .and_then(|d| d.dynamic_registration)
        .unwrap_or(false);
    let refresh_lenses = workspace_caps
        .and_then(|w| w.code_lens.as_ref())
        .and_then(|c| c.refresh_support)
        .unwrap_or(false);
    let freshness = Freshness {
        clock: options.clock,
        // Without watchers, a change the editor did not save (a `git
        // checkout`, a BUILD file edited elsewhere) never reaches the server.
        expiry: (!watch_files).then_some(BACKSTOP),
    };
    let ctx = HephLspContext::new(engine, options.listing_ttl, progress, freshness);
    if let RegistryState::Ready(r) = &registry {
        ctx.set_drivers(r.driver_source.clone());
    }
    let shared = Arc::clone(&ctx.shared);
    let result = serde_json::json!({
        "capabilities": capabilities(encoding),
        "serverInfo": ServerInfo { name: "heph".to_string(), version: None },
    });
    send(&connection, Response::new_ok(id, result));
    if folders.len() > 1 {
        let message = format!(
            "heph's BUILD-file server supports one workspace folder; using {} and ignoring the other {}",
            folders
                .first()
                .map_or_else(String::new, |f| f.display().to_string()),
            folders.len() - 1
        );
        let _sent = connection
            .sender
            .send(Message::Notification(Notification::new(
                "window/showMessage".to_string(),
                lsp_types::ShowMessageParams {
                    typ: lsp_types::MessageType::WARNING,
                    message,
                },
            )));
    }

    let mut server = Server {
        connection: &connection,
        backend: Backend::new(ctx),
        shared,
        encoding,
        init,
        root,
        documents: HashMap::new(),
        buffers: HashMap::new(),
        registry,
        shutting_down: false,
        watch_files,
        refresh_lenses,
        next_request: 0,
    };
    server.main_loop();
    Ok(())
}

/// Wait for `initialize`, answering every other request with
/// `ServerNotInitialized`. `None` when the client exits or hangs up first.
fn await_initialize(connection: &Connection) -> Option<(RequestId, Value)> {
    for msg in &connection.receiver {
        match msg {
            Message::Request(req) if req.method == "initialize" => {
                return Some((req.id, req.params));
            }
            Message::Request(req) => send(
                connection,
                Response::new_err(
                    req.id,
                    ErrorCode::ServerNotInitialized as i32,
                    format!("`{}` before `initialize`", req.method),
                ),
            ),
            Message::Notification(n) if n.method == "exit" => return None,
            Message::Notification(_) | Message::Response(_) => {}
        }
    }
    None
}

/// The capabilities heph declares: the stock analysis's, plus formatting and
/// the trigger characters, with the negotiated position encoding.
fn capabilities(encoding: Encoding) -> ServerCapabilities {
    let stock = Backend::<HephLspContext>::server_capabilities(LspServerSettings::default());
    let mut triggers = stock
        .completion_provider
        .as_ref()
        .and_then(|c| c.trigger_characters.clone())
        .unwrap_or_default();
    for t in TRIGGER_CHARACTERS {
        if !triggers.iter().any(|have| have == t) {
            triggers.push(t.to_string());
        }
    }
    ServerCapabilities {
        position_encoding: Some(encoding.kind()),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(triggers),
            ..stock.completion_provider.clone().unwrap_or_default()
        }),
        // `save`, so the client sends `didSave`: it drops the saved
        // package's cached listing.
        text_document_sync: Some(lsp_types::TextDocumentSyncCapability::Options(
            lsp_types::TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(lsp_types::TextDocumentSyncKind::FULL),
                save: Some(lsp_types::TextDocumentSyncSaveOptions::Supported(true)),
                ..lsp_types::TextDocumentSyncOptions::default()
            },
        )),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        // Served for any document the client sends, not only Starlark: a
        // client shows run buttons on every file by sending every file.
        code_lens_provider: Some(lsp_types::CodeLensOptions {
            resolve_provider: Some(false),
        }),
        ..stock
    }
}

fn send(connection: &Connection, resp: Response) {
    // The client hung up: the loop sees the closed channel next and returns.
    let _sent = connection.sender.send(Message::Response(resp));
}

fn parse<T: DeserializeOwned>(req: &Request) -> Result<T, Response> {
    serde_json::from_value(req.params.clone()).map_err(|e| {
        Response::new_err(
            req.id.clone(),
            ErrorCode::InvalidParams as i32,
            format!("invalid params for `{}`: {e}", req.method),
        )
    })
}

/// The params of `heph/packageTargets`. Its `workDoneToken` is read with
/// every request's, in [`Server::request`].
#[derive(Debug, serde::Deserialize)]
struct PackageTargetsParams {
    /// A file or a folder.
    uri: Uri,
}

/// The params of `heph/fileActions`. Its `workDoneToken` is read with every
/// request's, in [`Server::request`].
#[derive(Debug, serde::Deserialize)]
struct FileActionsParams {
    /// A file.
    uri: Uri,
}

/// A code lens's `heph.runAction` argument for `row`: the row as
/// `heph/fileActions` returns it, but with `symbols` always `[]`, since a
/// symbol lens carries its own symbol as the second argument and a file
/// lens runs none of them. Every other field is the row's.
fn lens_row(row: &Row) -> Value {
    let mut value = serde_json::to_value(row).unwrap_or(Value::Null);
    if let Some(symbols) = value.get_mut("symbols") {
        *symbols = Value::Array(Vec::new());
    }
    value
}

/// The code lenses of `actions`: one at the top of the file for each row
/// with a file-level button, one at each symbol's line for each symbol. Each
/// runs `heph.runAction`, with `[row]` for a file lens and `[row, symbol]`
/// for a symbol lens.
fn lenses(actions: &FileActions) -> Vec<CodeLens> {
    let lens = |line: u32, title: &str, arguments: Vec<Value>| CodeLens {
        range: Range::new(Position::new(line, 0), Position::new(line, 0)),
        command: Some(lsp_types::Command {
            title: title.to_string(),
            command: RUN_ACTION_COMMAND.to_string(),
            arguments: Some(arguments),
        }),
        data: None,
    };
    let mut out = Vec::new();
    for row in &actions.rows {
        let arg = lens_row(row);
        if row.scope.file() {
            out.push(lens(0, &row.label, vec![arg.clone()]));
        }
        for symbol in &row.symbols {
            let symbol_arg = serde_json::to_value(symbol).unwrap_or(Value::Null);
            out.push(lens(
                symbol.line,
                &symbol.label,
                vec![arg.clone(), symbol_arg],
            ));
        }
    }
    out
}

fn uri_key(uri: &Uri) -> Option<LspUri> {
    LspUri::try_from(uri.clone()).ok()
}

/// The stock hover's text, whichever shape it came in.
fn hover_text(hover: &Hover) -> String {
    let marked = |m: &MarkedString| match m {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString(ls) => format!("```{}\n{}\n```", ls.language, ls.value),
    };
    match &hover.contents {
        HoverContents::Markup(m) => m.value.clone(),
        HoverContents::Scalar(s) => marked(s),
        HoverContents::Array(items) => items.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
    }
}

/// Whether a stock hover is nothing but headings. The stock renderer gives an
/// undocumented global (`heph`) a level-one heading of its name and nothing
/// else, and answers anywhere on a dotted chain with its root's hover, so the
/// whole of `heph.fs.base(f).removesuffix(…)` showed a big `heph`.
fn is_heading_only(md: &str) -> bool {
    md.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .all(|l| l.starts_with('#'))
}

/// A located request: the document, the cursor's byte offset, and its
/// resolution.
struct Located {
    key: LspUri,
    offset: usize,
    resolution: Resolution,
}

impl Server<'_> {
    fn main_loop(&mut self) {
        while let Ok(msg) = self.connection.receiver.recv() {
            match msg {
                Message::Request(req) => {
                    let resp = self.request(req);
                    send(self.connection, resp);
                }
                Message::Notification(n) => {
                    if n.method == "exit" {
                        return;
                    }
                    self.notification(n);
                }
                Message::Response(_) => {}
            }
        }
    }

    fn request(&mut self, req: Request) -> Response {
        if self.shutting_down {
            return Response::new_err(
                req.id,
                ErrorCode::InvalidRequest as i32,
                format!("`{}` after `shutdown`", req.method),
            );
        }
        let id = req.id.clone();
        // An engine listing this request runs reports progress on the
        // client's token, when it sent one.
        let token = req
            .params
            .get("workDoneToken")
            .and_then(|t| serde_json::from_value::<lsp_types::ProgressToken>(t.clone()).ok());
        let progress = self.backend.context.listing().progress();
        progress.set_request_token(token);
        let result = self.dispatch(req);
        self.backend
            .context
            .listing()
            .progress()
            .set_request_token(None);
        match result {
            Ok(value) => Response::new_ok(id, value),
            Err(resp) => resp,
        }
    }

    fn dispatch(&mut self, req: Request) -> Result<Value, Response> {
        if let Some(empty) = self.not_starlark(&req) {
            return Ok(empty);
        }
        match req.method.as_str() {
            "shutdown" => {
                self.shutting_down = true;
                Ok(Value::Null)
            }
            "textDocument/completion" => parse(&req).map(|p| self.completion(p)),
            "textDocument/hover" => parse(&req).map(|p| self.hover(p)),
            "textDocument/definition" => parse(&req).map(|p| self.definition(p)),
            "textDocument/formatting" => Ok(self.formatting(&req.params)),
            "textDocument/documentSymbol" => parse(&req).map(|p| self.document_symbol(p)),
            "textDocument/codeLens" => parse(&req).map(|p| self.code_lens(p)),
            "heph/packageTargets" => self.package_targets(&req),
            "heph/fileActions" => self.file_actions(&req),
            #[cfg(feature = "test-support")]
            "heph/documents" => Ok(serde_json::json!({
                "documents": self.documents.len(),
                "parses": self.backend.parsed_documents(),
                "indexes": self.shared.len(),
            })),
            #[cfg(feature = "test-support")]
            "heph/cachedEntries" => Ok(serde_json::json!({
                "packages": self.backend.context.listing().cached_entries(),
            })),
            #[cfg(feature = "test-support")]
            "heph/explain" => parse::<lsp_types::TextDocumentPositionParams>(&req).map(|p| {
                self.locate(&p.text_document.uri, p.position)
                    .map_or(Value::Null, |l| l.resolution.to_json())
            }),
            other => Err(Response::new_err(
                req.id,
                ErrorCode::MethodNotFound as i32,
                format!("unhandled method `{other}`"),
            )),
        }
    }

    /// The empty answer to a Starlark request (completion, hover, definition,
    /// formatting, document symbols) on a document that is not Starlark, so
    /// neither heph nor the stock analysis reads a `.go` file as Starlark.
    /// `None` for any other request, or a Starlark document.
    fn not_starlark(&self, req: &Request) -> Option<Value> {
        let empty = match req.method.as_str() {
            "textDocument/completion"
            | "textDocument/hover"
            | "textDocument/definition"
            | "textDocument/formatting" => Value::Null,
            "textDocument/documentSymbol" => Value::Array(Vec::new()),
            _ => return None,
        };
        let key = req
            .params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Uri>().ok())
            .and_then(|u| uri_key(&u))?;
        (self.kind_of(&key, None) == DocKind::Other).then_some(empty)
    }

    /// What `key` is: an open document's kind as it was opened; else a BUILD
    /// file, a `.star` file or a document the client calls Starlark
    /// (`language_id`, from `didOpen`) is Starlark, and any other local file
    /// is not. A non-file URI the client gave no language for stays
    /// Starlark, as the stock analysis treated it.
    fn kind_of(&self, key: &LspUri, language_id: Option<&str>) -> DocKind {
        if self.documents.contains_key(key) {
            return DocKind::Starlark;
        }
        if self.buffers.contains_key(key) {
            return DocKind::Other;
        }
        let said_starlark = language_id.map(|l| l == STARLARK_LANGUAGE_ID);
        match key {
            LspUri::File(path) => {
                let starlark_file = self.is_build_file(path)
                    || path.extension().is_some_and(|ext| {
                        STARLARK_EXTENSIONS
                            .iter()
                            .any(|s| ext.eq_ignore_ascii_case(s))
                    });
                if starlark_file || said_starlark == Some(true) {
                    DocKind::Starlark
                } else {
                    DocKind::Other
                }
            }
            LspUri::Starlark(_) => DocKind::Starlark,
            LspUri::Other(_) => {
                if said_starlark == Some(false) {
                    DocKind::Other
                } else {
                    DocKind::Starlark
                }
            }
        }
    }

    fn notification(&mut self, n: Notification) {
        match n.method.as_str() {
            "textDocument/didOpen" => {
                if let Ok(p) = serde_json::from_value::<DidOpenTextDocumentParams>(n.params) {
                    let doc = p.text_document;
                    self.open(doc.uri, doc.text, doc.version, &doc.language_id);
                }
            }
            "textDocument/didChange" => {
                if let Ok(p) = serde_json::from_value::<DidChangeTextDocumentParams>(n.params)
                    && let Some(change) = p.content_changes.into_iter().next_back()
                {
                    // Full sync: the last change carries the whole text.
                    let uri = p.text_document.uri;
                    match uri_key(&uri).and_then(|k| self.buffers.get_mut(&k)) {
                        Some(buffer) => buffer.text = change.text,
                        None => self.update(uri, change.text, p.text_document.version),
                    }
                }
            }
            "initialized" => self.register_watchers(),
            // What is on disk changed: the engine lists this package anew.
            "textDocument/didSave" => {
                if let Ok(p) =
                    serde_json::from_value::<lsp_types::DidSaveTextDocumentParams>(n.params)
                    && let Some(LspUri::File(path)) = uri_key(&p.text_document.uri)
                {
                    let dropped = self.changed_on_disk(&path);
                    self.refresh_lenses_if(dropped);
                }
            }
            // A watched file changed on disk, saved by the editor or not.
            "workspace/didChangeWatchedFiles" => {
                if let Ok(p) =
                    serde_json::from_value::<lsp_types::DidChangeWatchedFilesParams>(n.params)
                {
                    let mut dropped = false;
                    for change in p.changes {
                        if let Some(LspUri::File(path)) = uri_key(&change.uri) {
                            dropped |= self.changed_on_disk(&path);
                        }
                    }
                    self.refresh_lenses_if(dropped);
                }
            }
            "textDocument/didClose" => {
                if let Ok(p) = serde_json::from_value::<DidCloseTextDocumentParams>(n.params) {
                    self.close(p.text_document.uri);
                }
            }
            // Every request is answered before the next message is read, so
            // a cancellation always names a request that is already done.
            "$/cancelRequest" => {}
            _ => {}
        }
    }

    /// `didOpen`: a Starlark document is evaluated, any other kept for the
    /// code lenses' scan only.
    fn open(&mut self, client_uri: Uri, text: String, version: i32, language_id: &str) {
        let Some(key) = uri_key(&client_uri) else {
            return;
        };
        match self.kind_of(&key, Some(language_id)) {
            DocKind::Starlark => self.update(client_uri, text, version),
            DocKind::Other => {
                self.buffers.insert(key, Buffer { text });
            }
        }
    }

    /// A Starlark document's new text, or a document the client changed
    /// without opening, classified by its path.
    fn update(&mut self, client_uri: Uri, text: String, version: i32) {
        let Some(key) = uri_key(&client_uri) else {
            return;
        };
        if self.kind_of(&key, None) == DocKind::Other {
            self.buffers.insert(key, Buffer { text });
            return;
        }
        // Lexed once per edit: the parse below (and its diagnostics) reads the
        // same token array the requests will.
        let tokens = Arc::new(lex::lex(&text));
        // Never waits: a snapshot that has landed hands its drivers to the
        // evaluation below (and re-evaluates the other open documents).
        let _ready = self.registry();
        let parsed = self.diagnose(&key, &client_uri, &text, &tokens, version);
        let ast_version = if parsed {
            Some(version)
        } else {
            self.documents.get(&key).and_then(|d| d.ast_version)
        };
        let outside_root = match self.documents.get(&key) {
            Some(prev) => prev.outside_root,
            None => matches!(&key, LspUri::File(p) if !self.root.contains(p)),
        };
        self.documents.insert(
            key,
            Document {
                uri: client_uri,
                text,
                version,
                tokens,
                ast_version,
                outside_root,
            },
        );
    }

    /// Parse and evaluate `text`, the open document `key` at `version`, and
    /// publish its diagnostics. Whether it parsed.
    fn diagnose(
        &self,
        key: &LspUri,
        client_uri: &Uri,
        text: &str,
        tokens: &Arc<Tokens>,
        version: i32,
    ) -> bool {
        self.shared.stage_tokens(key.clone(), Arc::clone(tokens));
        let (stock, parsed) = self.backend.validate(key, text.to_owned());
        let mut diagnostics: Vec<Diagnostic> = stock
            .into_iter()
            .map(|mut d| {
                d.range = self.stock_range(d.range, text);
                d
            })
            .collect();
        // Every lexer error too, not only the parser's first: the root cause
        // of each line.
        for err in tokens.errors.iter().filter(|e| e.publish) {
            let Some(t) = tokens.toks.get(err.token as usize) else {
                continue;
            };
            let range = Range::new(
                position::to_position(text, t.start as usize, self.encoding),
                position::to_position(text, t.end as usize, self.encoding),
            );
            if diagnostics.iter().any(|d| d.range.start == range.start) {
                continue;
            }
            diagnostics.push(Diagnostic {
                range,
                severity: Some(DiagnosticSeverity::ERROR),
                source: Some("starlark".to_string()),
                message: err.message.clone(),
                ..Default::default()
            });
        }
        self.publish(client_uri.clone(), diagnostics, Some(version));
        parsed
    }

    /// Re-evaluate every open document and republish its diagnostics: the
    /// registry snapshot just landed, and each was evaluated without the
    /// drivers' `Kwargs`, with no edit coming to correct it.
    fn rediagnose_open_documents(&mut self) {
        let parsed: Vec<(LspUri, bool)> = self
            .documents
            .iter()
            .map(|(key, doc)| {
                let parsed = self.diagnose(key, &doc.uri, &doc.text, &doc.tokens, doc.version);
                (key.clone(), parsed)
            })
            .collect();
        for (key, parsed) in parsed {
            if parsed && let Some(doc) = self.documents.get_mut(&key) {
                doc.ast_version = Some(doc.version);
            }
        }
    }

    fn close(&mut self, client_uri: Uri) {
        let Some(key) = uri_key(&client_uri) else {
            return;
        };
        // Never evaluated, so there is nothing to free and no diagnostic to
        // clear.
        if self.buffers.remove(&key).is_some() {
            return;
        }
        self.documents.remove(&key);
        self.backend.close(&key);
        self.shared.remove(&key);
        self.publish(client_uri, Vec::new(), None);
    }

    fn publish(&self, uri: Uri, diagnostics: Vec<Diagnostic>, version: Option<i32>) {
        let params = PublishDiagnosticsParams::new(uri, diagnostics, version);
        let _sent = self
            .connection
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/publishDiagnostics".to_string(),
                params,
            )));
    }

    /// The registry, once its snapshot has landed. Its drivers reach the
    /// context's evaluation as it lands, and every open document is
    /// re-evaluated with them.
    fn registry(&mut self) -> Option<Arc<Registry>> {
        if let RegistryState::Loading(rx) = &self.registry {
            match rx.try_recv() {
                Ok(r) => {
                    self.backend.context.set_drivers(r.driver_source.clone());
                    self.registry = RegistryState::Ready(Arc::new(r));
                    self.rediagnose_open_documents();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.registry = RegistryState::Failed;
                }
            }
        }
        match &self.registry {
            RegistryState::Ready(r) => Some(Arc::clone(r)),
            _ => None,
        }
    }

    /// The text of `uri`: the open document's, else the file on disk.
    fn text_of(&self, uri: &LspUri) -> Option<Cow<'_, str>> {
        match self.documents.get(uri) {
            Some(doc) => Some(Cow::Borrowed(doc.text.as_str())),
            None => match uri {
                LspUri::File(path) => std::fs::read_to_string(path).ok().map(Cow::Owned),
                _ => None,
            },
        }
    }

    /// A stock range (codemap lines, character columns) in the negotiated
    /// encoding, against `text`.
    fn stock_range(&self, range: Range, text: &str) -> Range {
        Range::new(
            position::from_codemap(text, range.start, self.encoding),
            position::from_codemap(text, range.end, self.encoding),
        )
    }

    /// Resolve a request position. `None` when the document is unknown or the
    /// position lies past its end: not a site, so the caller answers stock.
    fn locate(&mut self, uri: &Uri, pos: Position) -> Option<Located> {
        let key = uri_key(uri)?;
        let ready = self.registry().is_some();
        let doc = self.documents.get(&key)?;
        let offset = position::to_offset(&doc.text, pos, self.encoding)?;
        let overlay = self.shared.overlay(&key);
        let resolution = site::resolve(
            &site::Doc {
                text: &doc.text,
                tokens: &doc.tokens,
                overlay: overlay.as_deref(),
                ast: doc.ast_state(),
            },
            offset,
        );
        let resolution = if doc.outside_root {
            Resolution::none(site::Reason::OutsideRoot)
        } else if !ready && !matches!(resolution.site, Site::None | Site::ArgKey { .. }) {
            Resolution::none(site::Reason::ProvidersLoading)
        } else {
            resolution
        };
        Some(Located {
            key,
            offset,
            resolution,
        })
    }

    fn log(&self, method: &str, located: &Located, answered: usize, started: Instant) {
        tracing::debug!(
            method,
            site = located.resolution.site.kind(),
            reason = ?located.resolution.reason,
            degraded = ?located.resolution.degraded,
            answered,
            elapsed_us = started.elapsed().as_micros() as u64,
            "lsp: resolved"
        );
    }

    /// Run `f` with a handler context for the located document.
    fn with_ctx<T>(
        &self,
        key: &LspUri,
        registry: &Registry,
        f: impl FnOnce(&Ctx<'_>) -> T,
    ) -> Option<T> {
        let doc = self.documents.get(key)?;
        Some(f(&Ctx {
            text: &doc.text,
            tokens: &doc.tokens,
            uri: key,
            encoding: self.encoding,
            registry,
            shared: &self.shared,
            listing: &self.backend.context,
        }))
    }

    /// The `(line, byte column)` the stock analysis indexes by.
    fn stock_position(&self, key: &LspUri, offset: usize) -> Position {
        self.documents.get(key).map_or(Position::new(0, 0), |d| {
            position::newline_position(&d.text, offset)
        })
    }

    fn completion(&mut self, params: CompletionParams) -> Value {
        let started = Instant::now();
        let uri = params.text_document_position.text_document.uri.clone();
        let Some(located) = self.locate(&uri, params.text_document_position.position) else {
            return serde_json::json!([]);
        };
        // A trigger character on a non-site returns at once, without the
        // handlers or the engine: `:` only completes in an address-shaped
        // string, `/` only inside a string.
        if let Some(ctx) = &params.context
            && ctx.trigger_kind == CompletionTriggerKind::TRIGGER_CHARACTER
            && let Some(doc) = self.documents.get(&located.key)
        {
            let sdoc = site::Doc {
                text: &doc.text,
                tokens: &doc.tokens,
                overlay: None,
                ast: AstState::Current,
            };
            let fires = match ctx.trigger_character.as_deref() {
                Some(":") => site::colon_is_address(&sdoc, located.offset),
                Some("/") => site::slash_in_string(&sdoc, located.offset),
                _ => true,
            };
            if !fires {
                self.log("completion", &located, 0, started);
                return serde_json::json!([]);
            }
        }
        let items: Vec<CompletionItem> = match handlers::merge_for(&located.resolution.site) {
            Merge::PassThrough => self.stock_completion(params, &located),
            Merge::Prepend => {
                let stock = self.stock_completion(params, &located);
                // Parameters need no registry: they come from the document,
                // the loaded files and the builtins' docs.
                let registry = self.registry().unwrap_or_default();
                self.with_ctx(&located.key, &registry, |ctx| {
                    handlers::prepend(&located.resolution.site, ctx, stock)
                })
                .unwrap_or_default()
            }
            Merge::ByField => {
                let stock = self.stock_completion(params, &located);
                // A field's literals come from the registry; until it lands
                // the site resolves to `none` (see `locate`), so this branch
                // without one only passes the stock answer on.
                match self.registry() {
                    Some(registry) => self
                        .with_ctx(&located.key, &registry, |ctx| {
                            handlers::field_value(&located.resolution.site, ctx, stock)
                        })
                        .unwrap_or_default(),
                    None => stock,
                }
            }
            Merge::Replace => match self.registry() {
                Some(registry) => self
                    .with_ctx(&located.key, &registry, |ctx| {
                        handlers::items(&located.resolution.site, ctx)
                    })
                    .unwrap_or_default(),
                None => Vec::new(),
            },
        };
        self.log("completion", &located, items.len(), started);
        serde_json::to_value(items).unwrap_or_else(|_| serde_json::json!([]))
    }

    fn stock_completion(
        &self,
        mut params: CompletionParams,
        located: &Located,
    ) -> Vec<CompletionItem> {
        params.text_document_position.position = self.stock_position(&located.key, located.offset);
        let mut items = match self.backend.completion_options(params, &self.init) {
            Ok(CompletionResponse::Array(items)) => items,
            Ok(CompletionResponse::List(list)) => list.items,
            Err(e) => {
                tracing::debug!(error = e.format(), "lsp: stock completion failed");
                Vec::new()
            }
        };
        if let Some(text) = self.text_of(&located.key) {
            for item in &mut items {
                if let Some(lsp_types::CompletionTextEdit::Edit(edit)) = item.text_edit.as_mut() {
                    edit.range = self.stock_range(edit.range, &text);
                }
                for edit in item.additional_text_edits.iter_mut().flatten() {
                    edit.range = self.stock_range(edit.range, &text);
                }
            }
        }
        items
    }

    fn hover(&mut self, params: HoverParams) -> Value {
        let started = Instant::now();
        let uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let Some(located) = self.locate(&uri, params.text_document_position_params.position) else {
            return Value::Null;
        };
        let site = &located.resolution.site;
        let registry = self.registry().unwrap_or_default();
        let reg = &*registry;
        let hover = match site {
            Site::None | Site::ArgKey { .. } | Site::FieldValue { .. } => {
                self.stock_hover(params, &located, reg)
            }
            _ => self
                .with_ctx(&located.key, reg, |ctx| handlers::hover(site, ctx))
                .flatten(),
        };
        self.log("hover", &located, usize::from(hover.is_some()), started);
        hover.map_or(Value::Null, |h| {
            serde_json::to_value(h).unwrap_or(Value::Null)
        })
    }

    /// The stock hover, with the evaluation's enrichment: an undocumented
    /// local `def`'s signature when the stock has nothing. The targets a call
    /// declared are document symbols, not hover text.
    fn stock_hover(
        &self,
        mut params: HoverParams,
        located: &Located,
        reg: &Registry,
    ) -> Option<Hover> {
        params.text_document_position_params.position =
            self.stock_position(&located.key, located.offset);
        let stock = self.backend.hover_info(params, &self.init).ok();
        let range = stock.as_ref().and_then(|h| h.range).and_then(|r| {
            self.text_of(&located.key)
                .map(|text| self.stock_range(r, &text))
        });
        let mut md = stock
            .as_ref()
            .map(hover_text)
            .filter(|md| !is_heading_only(md))
            .unwrap_or_default();
        self.with_ctx(&located.key, reg, |ctx| {
            if md.is_empty()
                && let Some(doc) = handlers::def_fallback(ctx, located.offset)
            {
                md.push_str(&doc);
            }
        });
        if md.is_empty() {
            return None;
        }
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: md,
            }),
            range,
        })
    }

    /// The targets the document declares, from its last evaluation, after a
    /// BUILD file's `Listed targets` container: what the engine lists in its
    /// package (from disk, not the buffer) that no call in it declared. `[]`
    /// for a document that is not open.
    fn document_symbol(&self, params: DocumentSymbolParams) -> Value {
        let started = Instant::now();
        let key = uri_key(&params.text_document.uri);
        let symbols = key
            .as_ref()
            .and_then(|key| Some((key, self.shared.index(key)?)))
            .map(|(key, index)| {
                let mut symbols = Vec::new();
                if let LspUri::File(path) = key
                    && self.is_build_file(path)
                {
                    let pkg = handlers::pkg_of(&self.shared.root, path);
                    let listed = self.backend.context.listing().targets(&pkg);
                    symbols.extend(symbols::listed_container(&index, &pkg, &listed));
                }
                symbols.extend(symbols::document_symbols(&index, self.encoding));
                symbols
            })
            .unwrap_or_default();
        tracing::debug!(
            method = "documentSymbol",
            answered = symbols.len(),
            elapsed_us = started.elapsed().as_micros() as u64,
            "lsp: answered"
        );
        serde_json::to_value(symbols).unwrap_or_else(|_| serde_json::json!([]))
    }

    /// `heph/packageTargets`: every provider's targets in the package a file
    /// or folder URI names (a folder is the package directory, a file its
    /// parent), as `{ package, targets: ["//pkg:name", …] }`, sorted. The
    /// package need not have a BUILD file. A URI that names no package under
    /// the root is `InvalidParams`; a listing that fails is an error, never
    /// an empty list. See `docs/LSP.md`, "Custom requests".
    fn package_targets(&self, req: &Request) -> Result<Value, Response> {
        let params: PackageTargetsParams = parse(req)?;
        let invalid = |message: String| {
            Response::new_err(req.id.clone(), ErrorCode::InvalidParams as i32, message)
        };
        let uri = params.uri.as_str();
        let path = uri_to_file_path(&params.uri)
            .ok_or_else(|| invalid(format!("`{uri}` is not a local `file:` URI")))?;
        let meta = std::fs::metadata(&path)
            .map_err(|e| invalid(format!("`{}` cannot be read: {e}", path.display())))?;
        let dir = if meta.is_dir() {
            path.as_path()
        } else {
            path.parent().unwrap_or(&path)
        };
        let root = &self.shared.root;
        let package = handlers::pkg_of_dir(root, dir).ok_or_else(|| {
            invalid(format!(
                "`{}` is outside the heph root `{}`",
                path.display(),
                root.display()
            ))
        })?;
        let names = self
            .backend
            .context
            .listing()
            .try_targets(&package)
            .map_err(|e| {
                Response::new_err(
                    req.id.clone(),
                    ErrorCode::RequestFailed as i32,
                    format!("listing //{package}: {e:#}"),
                )
            })?;
        let targets: Vec<String> = names.iter().map(|n| format!("//{package}:{n}")).collect();
        Ok(serde_json::json!({ "package": package, "targets": targets }))
    }

    /// The open text of `key`, of either kind: what the symbol scan reads in
    /// place of the file on disk.
    fn open_text(&self, key: &LspUri) -> Option<&str> {
        match self.documents.get(key) {
            Some(doc) => Some(&doc.text),
            None => self.buffers.get(key).map(|b| b.text.as_str()),
        }
    }

    /// `textDocument/codeLens` on any document: a lens per file-level row
    /// and per symbol (see [`lenses`]), from the open text. A document
    /// outside the root gets none, and a resolution that fails gets none and
    /// is logged: lenses are a convenience, never an error in the editor.
    fn code_lens(&self, params: CodeLensParams) -> Value {
        let started = Instant::now();
        let Some(key) = uri_key(&params.text_document.uri) else {
            return Value::Array(Vec::new());
        };
        let LspUri::File(path) = &key else {
            return Value::Array(Vec::new());
        };
        if !self.root.holds_resolved(path) {
            return Value::Array(Vec::new());
        }
        let buffer = self.open_text(&key).map(str::as_bytes);
        let lenses = match self.backend.context.listing().file_actions(path, buffer) {
            Ok(actions) => lenses(&actions),
            Err(e) => {
                tracing::warn!(error = ?e, path = %path.display(), "lsp: file actions failed");
                Vec::new()
            }
        };
        tracing::debug!(
            method = "codeLens",
            answered = lenses.len(),
            elapsed_us = started.elapsed().as_micros() as u64,
            "lsp: answered"
        );
        serde_json::to_value(lenses).unwrap_or_else(|_| Value::Array(Vec::new()))
    }

    /// `heph/fileActions`: the rows and `skipped` of the file a URI names,
    /// as `heph inspect file --json` prints them, from the open text when the
    /// file is open. Errors mirror `heph/packageTargets`: `InvalidParams`
    /// for a URI that is not a local file, names nothing readable or a
    /// directory, or lies outside the root; `RequestFailed` when the engine
    /// fails. See `docs/LSP.md`, "Custom requests".
    fn file_actions(&self, req: &Request) -> Result<Value, Response> {
        let params: FileActionsParams = parse(req)?;
        let invalid = |message: String| {
            Response::new_err(req.id.clone(), ErrorCode::InvalidParams as i32, message)
        };
        let uri = params.uri.as_str();
        let path = uri_to_file_path(&params.uri)
            .ok_or_else(|| invalid(format!("`{uri}` is not a local `file:` URI")))?;
        let key = uri_key(&params.uri);
        let buffer = key.as_ref().and_then(|k| self.open_text(k));
        if buffer.is_none() {
            let meta = std::fs::metadata(&path)
                .map_err(|e| invalid(format!("`{}` cannot be read: {e}", path.display())))?;
            if meta.is_dir() {
                return Err(invalid(format!(
                    "`{}` is a directory, not a file",
                    path.display()
                )));
            }
        }
        if !self.root.holds_resolved(&path) {
            return Err(invalid(format!(
                "`{}` is outside the heph root `{}`",
                path.display(),
                self.root.path.display()
            )));
        }
        let actions = self
            .backend
            .context
            .listing()
            .file_actions(&path, buffer.map(str::as_bytes))
            .map_err(|e| {
                Response::new_err(
                    req.id.clone(),
                    ErrorCode::RequestFailed as i32,
                    format!("the actions of {}: {e:#}", path.display()),
                )
            })?;
        serde_json::to_value(&actions).map_err(|e| {
            Response::new_err(
                req.id.clone(),
                ErrorCode::InternalError as i32,
                format!("serializing the actions of {}: {e}", path.display()),
            )
        })
    }

    /// `path` changed on disk (`didSave`, `didChangeWatchedFiles`): its
    /// package's listings drop, and the code lenses' entries by D14's rule —
    /// every package's for a file that shapes many
    /// ([`Self::shapes_many_packages`]), else its own package's. Whether any
    /// lens entry was dropped.
    fn changed_on_disk(&self, path: &std::path::Path) -> bool {
        let listing = self.backend.context.listing();
        listing.saved(&handlers::pkg_of(&self.shared.root, path));
        if self.shapes_many_packages(path) {
            return listing.drop_all_entries();
        }
        self.root
            .rel_dir(path)
            .is_some_and(|dir| listing.drop_entries_of(&dir))
    }

    /// A change to `path` can change targets in any number of packages: a
    /// BUILD file (a new or removed package moves every file below it), a
    /// `.star` file (a macro), the workspace config, or a Go module file.
    fn shapes_many_packages(&self, path: &std::path::Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        self.is_build_file(path)
            || path.extension().is_some_and(|ext| {
                STARLARK_EXTENSIONS
                    .iter()
                    .any(|s| ext.eq_ignore_ascii_case(s))
            })
            || matches!(name, "go.mod" | "go.sum" | "go.work")
            || name.ends_with(".hephconfig")
            || name.ends_with(".hephconfig2")
    }

    /// Register heph's file watchers (D14) when the client registers them
    /// dynamically: the BUILD-file patterns and [`WATCHED_GLOBS`], so a
    /// change the editor did not save (a `git checkout`, a file written by
    /// another tool) still drops the lens entries. The client's answer is
    /// not waited for: a client that refuses keeps the lenses fresh on its
    /// own saves only.
    fn register_watchers(&mut self) {
        if !self.watch_files {
            return;
        }
        let watchers: Vec<Value> = self
            .shared
            .patterns
            .iter()
            .map(|p| format!("**/{}", p.as_str()))
            .chain(WATCHED_GLOBS.iter().map(|g| (*g).to_string()))
            .map(|g| serde_json::json!({ "globPattern": g }))
            .collect();
        let params = serde_json::json!({
            "registrations": [{
                "id": WATCHERS_REGISTRATION_ID,
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": { "watchers": watchers },
            }],
        });
        self.send_request("client/registerCapability", params);
    }

    /// Ask the client to request the code lenses again
    /// (`workspace/codeLens/refresh`) when `dropped` and it can.
    fn refresh_lenses_if(&mut self, dropped: bool) {
        if dropped && self.refresh_lenses {
            self.send_request("workspace/codeLens/refresh", Value::Null);
        }
    }

    /// Send the client a request whose response the loop ignores.
    fn send_request(&mut self, method: &str, params: Value) {
        let id = RequestId::from(format!("heph/{}", self.next_request));
        self.next_request += 1;
        // The client hung up: the loop sees the closed channel next.
        let _sent = self.connection.sender.send(Message::Request(Request::new(
            id,
            method.to_string(),
            params,
        )));
    }

    /// `path`'s file name matches the buildfile provider's patterns: it is a
    /// package's BUILD file, not a `.star` file loaded from one.
    fn is_build_file(&self, path: &std::path::Path) -> bool {
        path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            self.shared.patterns.iter().any(|p| p.matches(&name))
        })
    }

    fn definition(&mut self, params: GotoDefinitionParams) -> Value {
        let started = Instant::now();
        let uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let Some(located) = self.locate(&uri, params.text_document_position_params.position) else {
            return serde_json::json!([]);
        };
        let site = located.resolution.site.clone();
        let empty = Registry::default();
        let heph = self
            .with_ctx(&located.key, &empty, |ctx| handlers::definition(&site, ctx))
            .flatten();
        let links = match heph {
            Some(links) => links,
            None => self.stock_definition(params, &located),
        };
        self.log("definition", &located, links.len(), started);
        serde_json::to_value(links).unwrap_or_else(|_| serde_json::json!([]))
    }

    /// The stock definition; a loaded name it could only resolve to its
    /// `load` line (or not at all) jumps to its `def` in whichever of the
    /// package's files defines it.
    fn stock_definition(
        &self,
        mut params: GotoDefinitionParams,
        located: &Located,
    ) -> Vec<LocationLink> {
        params.text_document_position_params.position =
            self.stock_position(&located.key, located.offset);
        let mut links = match self.backend.find_definition(params, &self.init) {
            Ok(GotoDefinitionResponse::Link(links)) => links,
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::debug!(error = e.format(), "lsp: stock definition failed");
                Vec::new()
            }
        };
        for link in &mut links {
            if let (Some(range), Some(text)) =
                (link.origin_selection_range, self.text_of(&located.key))
            {
                link.origin_selection_range = Some(self.stock_range(range, &text));
            }
            if let Some(target) = uri_key(&link.target_uri)
                && let Some(text) = self.text_of(&target)
            {
                link.target_range = self.stock_range(link.target_range, &text);
                link.target_selection_range = self.stock_range(link.target_selection_range, &text);
            }
        }
        let elsewhere = links
            .iter()
            .any(|l| uri_key(&l.target_uri).as_ref() != Some(&located.key));
        if elsewhere {
            return links;
        }
        let Some(doc) = self.documents.get(&located.key) else {
            return links;
        };
        let word = doc
            .tokens
            .toks
            .iter()
            .find(|t| {
                t.kind == lex::Kind::Ident
                    && t.start as usize <= located.offset
                    && located.offset <= t.end as usize
            })
            .map(lex::Tok::range);
        let loaded = self
            .shared
            .overlay(&located.key)
            .map(|o| o.loaded.clone())
            .unwrap_or_default();
        let empty = Registry::default();
        let jump = word.and_then(|w| {
            self.with_ctx(&located.key, &empty, |ctx| {
                handlers::loaded_definition(ctx, w, &loaded)
            })
            .flatten()
        });
        match jump {
            Some(link) => vec![link],
            None => links,
        }
    }

    fn formatting(&self, params: &Value) -> Value {
        let key = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Uri>().ok())
            .and_then(|u| uri_key(&u));
        let Some(key) = key else {
            return Value::Null;
        };
        let Some(doc) = self.documents.get(&key) else {
            return Value::Null;
        };
        let name = key.path().to_string_lossy().into_owned();
        handlers::format(&name, &doc.text, &*self.shared.engine, self.encoding)
    }
}
