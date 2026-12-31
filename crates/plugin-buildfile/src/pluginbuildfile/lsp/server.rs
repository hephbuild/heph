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
use super::handlers::{self, Ctx, Merge, Registry};
use super::index::SharedState;
use super::lens::{self, Lenses};
use super::lex::{self, Tokens};
use super::plugin_errors::{self, FileError};
use super::position::{self, Encoding};
use super::sessions::{LspSessions, PollCommand, Poller, SessionTimer, WorkspaceRoot};
use super::site::{self, AstState, Resolution, Site};
use super::stand_in::StandIn;
use super::symbols;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use hplugin::load_error::PluginsNotLoaded;
use hplugin::lsp::{FileTargetsError, FileTargetsQuery, LspEngine};
use hplugin::provider::TargetMeta;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CompletionItem, CompletionOptions, CompletionParams, CompletionResponse, CompletionTriggerKind,
    Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DocumentSymbolParams, GotoDefinitionParams, GotoDefinitionResponse,
    Hover, HoverContents, HoverParams, InitializeParams, LocationLink, MarkedString, MarkupContent,
    MarkupKind, OneOf, Position, PublishDiagnosticsParams, Range, ServerCapabilities, ServerInfo,
    Uri,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vendored_starlark_lsp::server::{Backend, LspServerSettings, LspUri};
use vendored_starlark_lsp::uri::{file_path_to_uri, uri_to_file_path};

/// The completion trigger characters heph declares: `.` for namespace
/// members, quotes for string values, `/` and `:` for addresses.
const TRIGGER_CHARACTERS: [&str; 5] = [".", "\"", "'", "/", ":"];

/// Options for [`run_with`]; [`Default`] is what `heph tool build-lsp` uses.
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
    /// Where this workspace's heph sessions are read from; `None`: no
    /// session progress, and `heph/sessions` answers `[]`.
    pub sessions: Option<Arc<dyn LspSessions>>,
    /// What the session poller waits with.
    pub session_timer: SessionTimer,
    /// The session poll interval while a session of this workspace is live
    /// and the window is focused.
    pub session_live_interval: Duration,
    /// The session poll interval otherwise. An unfocused window that shows no
    /// session is not polled for.
    pub session_idle_interval: Duration,
    /// How long a `textDocument/codeLens` waits for its rows before
    /// answering with the cached ones and refreshing later.
    pub lens_wait: Duration,
    /// Builds a new engine when one of the engine's local plugin files
    /// ([`LspEngine::local_plugin_paths`]) or the root's config file
    /// changes; `None`: the engine the server started with serves until it
    /// exits.
    pub rebuild: Option<EngineFactory>,
    /// How long the client must be quiet before a stale engine is replaced
    /// with no request asking for it: a plugin's errors show on a save.
    pub rebuild_quiet: Duration,
    /// Why the engine the server starts with is a stand-in, when its own did
    /// not build ([`run`]).
    pub not_built: Option<Arc<anyhow::Error>>,
}

/// Builds the server's engine: `heph tool build-lsp`'s first, and each one
/// that replaces it after a local plugin or the config file changed. Called
/// on the loop's thread, which has the runtime entered.
#[derive(Clone)]
pub struct EngineFactory {
    root: std::path::PathBuf,
    build: Arc<dyn Fn() -> anyhow::Result<Arc<dyn LspEngine>> + Send + Sync>,
}

impl EngineFactory {
    /// `build` makes an engine of the workspace at `root`.
    pub fn new(
        root: std::path::PathBuf,
        build: impl Fn() -> anyhow::Result<Arc<dyn LspEngine>> + Send + Sync + 'static,
    ) -> EngineFactory {
        EngineFactory {
            root,
            build: Arc::new(build),
        }
    }

    /// A new engine.
    pub fn build(&self) -> anyhow::Result<Arc<dyn LspEngine>> {
        (self.build)()
    }
}

/// [`run_with`] on an engine `engines` builds. One that does not build (a
/// broken plugin or config file) does not end the server: a stand-in serves
/// the syntax alone until a change lets a build succeed.
pub fn run(
    connection: Connection,
    engines: EngineFactory,
    options: RunOptions,
) -> anyhow::Result<()> {
    let (engine, not_built) = match engines.build() {
        Ok(engine) => (engine, None),
        Err(e) => {
            let error = format!("{e:#}");
            tracing::error!(%error, "lsp: the engine did not build; checking the syntax only");
            let root = engines.root.clone();
            let engine: Arc<dyn LspEngine> = Arc::new(StandIn { root });
            (engine, Some(Arc::new(e)))
        }
    };
    let options = RunOptions {
        rebuild: Some(engines),
        not_built,
        ..options
    };
    run_with(connection, engine, options)
}

impl std::fmt::Debug for EngineFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EngineFactory")
    }
}

impl Default for RunOptions {
    fn default() -> RunOptions {
        RunOptions {
            rebuild: None,
            rebuild_quiet: Duration::from_millis(200),
            not_built: None,
            registry_wait: Duration::from_secs(5),
            listing_ttl: super::listing::LISTING_TTL,
            sessions: None,
            session_timer: SessionTimer::default(),
            session_live_interval: super::sessions::LIVE_INTERVAL,
            session_idle_interval: super::sessions::IDLE_INTERVAL,
            lens_wait: lens::LENS_WAIT,
        }
    }
}

/// One open document: its text and everything derived from it, freed on
/// `didClose`.
struct Document {
    /// The URI as the client sent it: what its diagnostics are published to.
    uri: Uri,
    /// Shared, not copied, with every resolution of this text: a lens and
    /// `heph/fileTargets` hand the resolver this allocation, and a lens
    /// answer for it is recognised by pointer before its bytes.
    text: Arc<str>,
    version: i32,
    tokens: Arc<Tokens>,
    /// The version of the last text that parsed, if any did.
    ast_version: Option<i32>,
    /// Outside the bound repo: stock answers only, `reason: outside_root`.
    outside_root: bool,
    /// A source file (a `file:` document that is neither a BUILD file nor
    /// `.star`/`.bzl`): kept as text for its lenses, never lexed, parsed or
    /// diagnosed, and every Starlark request answers it empty.
    source: bool,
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
    documents: HashMap<LspUri, Document>,
    registry: RegistryState,
    shutting_down: bool,
    /// The next id of a request heph sends the client.
    next_request: u64,
    /// Where `heph/sessions` reads from, and the root it and the poller
    /// match sessions against (one match, so the two never disagree).
    sessions: Option<(Arc<dyn LspSessions>, WorkspaceRoot)>,
    /// The session poller, while it runs: only for a client that takes
    /// server-created progress (`window.workDoneProgress`).
    poller: Option<Poller>,
    /// The progress items of the live sessions the client was shown.
    session_progress: super::sessions::Progress,
    /// The lenses, for a client that runs `heph.run`
    /// (`initializationOptions.runCommand`); `None`: `textDocument/codeLens`
    /// answers `[]`.
    lenses: Option<Lenses>,
    /// Signalled when lenses a request was answered without have landed.
    lens_landed: Option<crossbeam_channel::Receiver<()>>,
    /// The client takes `workspace/codeLens/refresh`.
    lens_refresh: bool,
    /// Register a `**/*` file watcher at `initialized`: the client opted
    /// into lenses and registers watchers dynamically.
    watch_files: bool,
    /// Builds the engine that replaces this one; `None`: never replaced.
    rebuild: Option<EngineFactory>,
    /// What a replacement context's listings live for.
    listing_ttl: Duration,
    /// The engine's local plugin files: a change under one marks it stale.
    plugin_paths: PluginPaths,
    /// A local plugin or the config file changed since the engine was
    /// built: the next request builds a new one first, or the loop does once
    /// the client is quiet. A burst of saves is one rebuild.
    stale: bool,
    rebuild_quiet: Duration,
    /// Why the engine is a stand-in, until the client is told.
    not_built: Option<Arc<anyhow::Error>>,
    /// The latest build failed: its errors are the ones shown.
    build_failed: bool,
    /// What is shown of the plugins' errors, by file (canonical).
    plugin_errors: HashMap<std::path::PathBuf, FileErrors>,
}

/// A plugin's errors in one file.
struct FileErrors {
    /// The file as it was when they were found: an open document shows them
    /// while it holds this text, so none is ever at a line that has moved.
    text: String,
    errors: Vec<FileError>,
}

/// [`LspEngine::local_plugin_paths`], each as given and canonical (an editor
/// may spell a path either way, `/var` against `/private/var` on macOS).
/// Read once per engine: the engine's plugins do not change under it.
#[derive(Default)]
struct PluginPaths(Vec<(std::path::PathBuf, Option<std::path::PathBuf>)>);

impl PluginPaths {
    fn of(engine: &dyn LspEngine) -> PluginPaths {
        let mut paths = PluginPaths::default();
        paths.add(engine.local_plugin_paths());
        paths
    }

    fn add(&mut self, paths: impl IntoIterator<Item = std::path::PathBuf>) {
        for p in paths {
            if !self.0.iter().any(|(given, _)| *given == p) {
                let canonical = p.canonicalize().ok().filter(|c| *c != p);
                self.0.push((p, canonical));
            }
        }
    }

    /// The files of the plugins that failed to load too: the engine that
    /// serves may know none of them (a plugin just added to the config).
    fn add_failed(&mut self, e: &anyhow::Error) {
        if let Some(failed) = PluginsNotLoaded::of(e) {
            self.add(failed.local_paths.iter().cloned());
        }
    }

    /// `p` is one of the paths or under one (component-wise: `plugins/a`
    /// holds `plugins/a/x`, not `plugins/ab`).
    fn covers(&self, p: &std::path::Path) -> bool {
        self.0.iter().any(|(given, canonical)| {
            p.starts_with(given) || canonical.as_ref().is_some_and(|c| p.starts_with(c))
        })
    }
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

    /// `p` relative to the root, `/`-joined, whichever way it is spelled
    /// (an existing file is canonicalized as a last resort). `None` outside
    /// the root, or for a path with a `..` in it.
    fn relative(&self, p: &std::path::Path) -> Option<String> {
        let rel = p
            .strip_prefix(&self.path)
            .ok()
            .or_else(|| p.strip_prefix(self.canonical.as_ref()?).ok())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                let pc = p.canonicalize().ok()?;
                Some(
                    pc.strip_prefix(self.canonical.as_ref()?)
                        .ok()?
                        .to_path_buf(),
                )
            })?;
        let mut parts = Vec::new();
        for c in rel.components() {
            match c {
                std::path::Component::Normal(s) => parts.push(s.to_str()?),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        Some(parts.join("/"))
    }
}

/// Whether a change to `name` (a file name) can change what a provider
/// lists, the way an ordinary source file's content cannot: a `.star` file
/// or the config file. A BUILD file is [`Server::is_build_file`]'s.
fn changes_every_listing(name: &str) -> bool {
    name.ends_with(".star") || hconfig::CONFIG_FILE_NAMES.contains(&name)
}

/// The params of `heph/fileTargets`.
#[derive(Debug, serde::Deserialize)]
struct FileTargetsParams {
    uri: Uri,
    /// 1-based.
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    explain: bool,
}

/// The one response a request answered off the loop owes its client.
/// Dropped unsent (its thread panicked, or never started), it answers
/// `RequestFailed`, so the client is never left waiting.
struct OwedResponse {
    sender: crossbeam_channel::Sender<Message>,
    /// `None` once sent.
    id: Option<RequestId>,
}

impl OwedResponse {
    fn send(mut self, response: impl FnOnce(RequestId) -> Response) {
        if let Some(id) = self.id.take() {
            // The client hung up: nobody is left to answer.
            let _sent = self.sender.send(Message::Response(response(id)));
        }
    }
}

impl Drop for OwedResponse {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let why = if std::thread::panicking() {
            "resolving the file's targets panicked"
        } else {
            "the thread resolving the file's targets did not start"
        };
        tracing::error!(?id, "lsp: {why}");
        let _sent = self.sender.send(Message::Response(Response::new_err(
            id,
            ErrorCode::RequestFailed as i32,
            format!("{why} (see the server log)"),
        )));
    }
}

/// Serve on `connection` until `exit`, or until the client hangs up, then
/// return. The transport-free half of `serve_stdio`: the editor-shaped
/// harness in `tests/lsp.rs` drives it over an in-memory connection.
pub fn run_with(
    connection: Connection,
    engine: Arc<dyn LspEngine>,
    options: RunOptions,
) -> anyhow::Result<()> {
    // The registry is read once per server start, off the loop's thread.
    let (tx, rx) = crossbeam_channel::bounded(1);
    let snapshot_engine = Arc::clone(&engine);
    std::thread::spawn(move || {
        // The receiver may be gone if the client already left.
        let _sent = tx.send(Registry::snapshot(&*snapshot_engine));
    });

    let Some((id, params)) = await_initialize(&connection) else {
        return Ok(());
    };
    // Only one workspace is served: the first folder the editor sends (or its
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
    // Lenses run `heph.run`, a client command: a client that has not said it
    // handles it gets none, rather than a lens that does nothing.
    let run_command = init
        .initialization_options
        .as_ref()
        .and_then(|o| o.get("runCommand"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !run_command {
        tracing::info!(
            "lsp: serving no code lenses: the client did not set `initializationOptions.runCommand: true`, \
             which says it runs the `heph.run` command they carry"
        );
    }
    let workspace_caps = init.capabilities.workspace.as_ref();
    let lens_refresh = workspace_caps
        .and_then(|w| w.code_lens.as_ref())
        .and_then(|c| c.refresh_support)
        .unwrap_or(false);
    let watch_files = run_command
        && workspace_caps
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|d| d.dynamic_registration)
            .unwrap_or(false);
    let ctx = HephLspContext::new(Arc::clone(&engine), options.listing_ttl, progress);
    if let RegistryState::Ready(r) = &registry {
        ctx.set_drivers(r.driver_source.clone());
    }
    // Watched only by a server that can act on a change.
    let mut plugin_paths = if options.rebuild.is_some() {
        PluginPaths::of(&*engine)
    } else {
        PluginPaths::default()
    };
    if let Some(e) = &options.not_built {
        plugin_paths.add_failed(e);
    }
    let (lenses, lens_landed) = if run_command {
        let (landed_tx, landed_rx) = crossbeam_channel::unbounded();
        let lenses = Lenses::new(
            engine,
            ctx.runtime().clone(),
            options.lens_wait,
            // The loop is gone: nothing is left to refresh.
            Arc::new(move || {
                let _sent = landed_tx.send(());
            }),
        );
        (Some(lenses), Some(landed_rx))
    } else {
        (None, None)
    };
    let shared = Arc::clone(&ctx.shared);
    let result = serde_json::json!({
        "capabilities": capabilities(encoding, run_command),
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

    let sessions = options
        .sessions
        .map(|s| (s, WorkspaceRoot::new(&root.path.to_string_lossy())));
    let mut server = Server {
        connection: &connection,
        backend: Backend::new(ctx),
        shared,
        encoding,
        init,
        root,
        documents: HashMap::new(),
        registry,
        shutting_down: false,
        next_request: 0,
        sessions: sessions.clone(),
        poller: None,
        session_progress: super::sessions::Progress::new(),
        lenses,
        lens_landed,
        lens_refresh,
        watch_files,
        rebuild: options.rebuild,
        listing_ttl: options.listing_ttl,
        plugin_paths,
        stale: false,
        rebuild_quiet: options.rebuild_quiet,
        build_failed: options.not_built.is_some(),
        not_built: options.not_built,
        plugin_errors: HashMap::new(),
    };
    // Progress is the poller's only output: a client that cannot show it
    // costs no read at all.
    if let Some((sessions, session_root)) = sessions
        && create_progress
    {
        match Poller::start(
            sessions,
            session_root,
            options.session_timer,
            (options.session_live_interval, options.session_idle_interval),
        ) {
            Ok(p) => server.poller = Some(p),
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "no session progress"),
        }
    }
    server.main_loop();
    // Stopped before returning, whichever way the loop ended: joined, or
    // left behind only when stuck past `Poller::stop`'s timeout.
    if let Some(mut poller) = server.poller.take() {
        poller.stop();
    }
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
/// the trigger characters, with the negotiated position encoding; code
/// lenses only for a client that runs `heph.run`.
fn capabilities(encoding: Encoding, lenses: bool) -> ServerCapabilities {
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
        signature_help_provider: Some(lsp_types::SignatureHelpOptions {
            trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
            retrigger_characters: Some(vec![",".to_string()]),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        code_lens_provider: lenses.then_some(lsp_types::CodeLensOptions {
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

/// The params of `heph/windowFocus`.
#[derive(serde::Deserialize)]
struct WindowFocusParams {
    focused: bool,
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
/// else. It also answers anywhere on a dotted chain with its root's hover.
/// Without this check, all of `heph.fs.base(f).removesuffix(…)` shows a big
/// `heph`.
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
        loop {
            // A session view wakes the loop with no client message.
            let never = crossbeam_channel::never();
            let views = self.poller.as_ref().map_or(&never, |p| &p.views);
            // Lenses a request was answered without landing wake it too.
            let no_lenses = crossbeam_channel::never();
            let landed = self.lens_landed.as_ref().unwrap_or(&no_lenses);
            // So does a stale engine, once no message came for a while.
            let quiet = if self.stale && !self.shutting_down {
                crossbeam_channel::after(self.rebuild_quiet)
            } else {
                crossbeam_channel::never()
            };
            // And a registry snapshot `initialize` did not wait for: it may
            // have errors to show.
            let snapshot = match &self.registry {
                RegistryState::Loading(rx) => rx.clone(),
                _ => crossbeam_channel::never(),
            };
            let msg = crossbeam_channel::select! {
                recv(snapshot) -> registry => {
                    self.registry_landed(registry.ok());
                    continue;
                },
                recv(quiet) -> _ => {
                    self.rebuild_engine();
                    continue;
                },
                recv(landed) -> signal => {
                    match signal {
                        Ok(()) => {
                            // One refresh for every lens that landed meanwhile.
                            while self.lens_landed.as_ref().is_some_and(|l| l.try_recv().is_ok()) {}
                            self.refresh_lenses();
                        }
                        Err(_) => self.lens_landed = None,
                    }
                    continue;
                },
                recv(self.connection.receiver) -> msg => match msg {
                    Ok(msg) => {
                        // A view the poller sent before this message is shown
                        // before it is handled, whichever `select!` picked.
                        while let Some(view) =
                            self.poller.as_ref().and_then(|p| p.views.try_recv().ok())
                        {
                            self.show_sessions(view);
                        }
                        msg
                    }
                    Err(_) => return,
                },
                recv(views) -> view => {
                    match view {
                        Ok(view) => self.show_sessions(view),
                        // The poller is gone (it panicked): no more views, so
                        // end every item it showed rather than leave them
                        // spinning.
                        Err(_) => {
                            self.show_sessions(super::sessions::SessionView::default());
                            if let Some(mut p) = self.poller.take() {
                                p.stop();
                            }
                        }
                    }
                    continue;
                },
            };
            match msg {
                Message::Request(req) => {
                    if let Some(resp) = self.request(req) {
                        send(self.connection, resp);
                    }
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

    /// The response to `req`, or `None` when a thread sends it later.
    fn request(&mut self, req: Request) -> Option<Response> {
        if self.shutting_down {
            return Some(Response::new_err(
                req.id,
                ErrorCode::InvalidRequest as i32,
                format!("`{}` after `shutdown`", req.method),
            ));
        }
        if self.stale {
            self.rebuild_engine();
        }
        if req.method == "heph/fileTargets" {
            return self.file_targets(req);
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
        Some(match result {
            Ok(value) => Response::new_ok(id, value),
            Err(resp) => resp,
        })
    }

    fn dispatch(&mut self, req: Request) -> Result<Value, Response> {
        match req.method.as_str() {
            "shutdown" => {
                self.shutting_down = true;
                // Nothing is shown after `shutdown`: stop reading sessions.
                if let Some(mut p) = self.poller.take() {
                    p.stop();
                }
                Ok(Value::Null)
            }
            "heph/sessions" => self.list_sessions(&req),
            "textDocument/completion" => parse(&req).map(|p| self.completion(p)),
            "textDocument/hover" => parse(&req).map(|p| self.hover(p)),
            "textDocument/signatureHelp" => parse(&req).map(|p| self.signature_help(p)),
            "textDocument/definition" => parse(&req).map(|p| self.definition(p)),
            "textDocument/formatting" => Ok(self.formatting(&req.params)),
            "textDocument/documentSymbol" => parse(&req).map(|p| self.document_symbol(p)),
            "textDocument/codeLens" => parse(&req).map(|p| self.code_lens(p)),
            "heph/packageTargets" => self.package_targets(&req),
            #[cfg(feature = "test-support")]
            "heph/documents" => Ok(serde_json::json!({
                "documents": self.documents.len(),
                "parses": self.backend.parsed_documents(),
                "indexes": self.shared.len(),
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

    fn notification(&mut self, n: Notification) {
        match n.method.as_str() {
            "textDocument/didOpen" => {
                if let Ok(p) = serde_json::from_value::<DidOpenTextDocumentParams>(n.params) {
                    let doc = p.text_document;
                    self.update(doc.uri, doc.text, doc.version);
                }
            }
            "textDocument/didChange" => {
                if let Ok(p) = serde_json::from_value::<DidChangeTextDocumentParams>(n.params)
                    && let Some(change) = p.content_changes.into_iter().next_back()
                {
                    // Full sync: the last change carries the whole text.
                    self.update(p.text_document.uri, change.text, p.text_document.version);
                }
            }
            // What is on disk changed: the engine lists this package anew.
            "textDocument/didSave" => {
                if let Ok(p) =
                    serde_json::from_value::<lsp_types::DidSaveTextDocumentParams>(n.params)
                    && let Some(LspUri::File(path)) = uri_key(&p.text_document.uri)
                {
                    self.note_engine_change(&path);
                    let pkg = handlers::pkg_of(&self.shared.root, &path);
                    self.backend.context.listing().saved(&pkg);
                    // A source file's content changes no listing: its lenses
                    // follow its text, through the scan's content-keyed cache.
                    if self.changes_listing(&path) {
                        let mut scope = lens::Scope::default();
                        self.invalidate(&path, &mut scope);
                        self.invalidate_lenses(&scope);
                    }
                }
            }
            "workspace/didChangeWatchedFiles" => {
                if let Ok(p) =
                    serde_json::from_value::<lsp_types::DidChangeWatchedFilesParams>(n.params)
                {
                    self.files_changed(p.changes);
                }
            }
            "initialized" => {
                if self.watch_files {
                    self.register_watcher();
                }
                self.show_first_errors();
            }
            "textDocument/didClose" => {
                if let Ok(p) = serde_json::from_value::<DidCloseTextDocumentParams>(n.params) {
                    self.close(p.text_document.uri);
                }
            }
            // The editor window gained or lost focus: without it, sessions
            // are polled only while one is shown, and slower.
            "heph/windowFocus" => {
                if let Ok(p) = serde_json::from_value::<WindowFocusParams>(n.params)
                    && let Some(poller) = &self.poller
                {
                    poller.send(PollCommand::Focus(p.focused));
                }
            }
            // Every request is answered before the next message is read, so
            // a cancellation always names a request that is already done.
            "$/cancelRequest" => {}
            _ => {}
        }
    }

    fn update(&mut self, client_uri: Uri, text: String, version: i32) {
        let Some(key) = uri_key(&client_uri) else {
            return;
        };
        let outside_root = match self.documents.get(&key) {
            Some(prev) => prev.outside_root,
            // A Starlark plugin's module (a stored asset, reached through a
            // go-to-definition) is served wherever its file is.
            None => matches!(&key, LspUri::File(p) if !self.root.contains(p)
                && crate::pluginbuildfile::scripted::module_at(
                    &self.shared.engine.function_registry(),
                    p,
                )
                .is_none()),
        };
        if let LspUri::File(path) = &key
            && !self.is_starlark(path)
        {
            // A Go or Python file opened for its lenses: no Starlark error on
            // it, ever.
            self.documents.insert(
                key,
                Document {
                    uri: client_uri,
                    text: Arc::from(text),
                    version,
                    tokens: Arc::new(lex::lex("")),
                    ast_version: None,
                    outside_root,
                    source: true,
                },
            );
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
        self.documents.insert(
            key,
            Document {
                uri: client_uri,
                text: Arc::from(text),
                version,
                tokens,
                ast_version,
                outside_root,
                source: false,
            },
        );
    }

    /// A Starlark file: a BUILD file, or a `.star`/`.bzl` one.
    fn is_starlark(&self, path: &std::path::Path) -> bool {
        self.is_build_file(path) || path.extension().is_some_and(|e| e == "star" || e == "bzl")
    }

    /// A change to `path`'s content can change what a provider lists: a
    /// BUILD file, a `.star` file or the config file.
    fn changes_listing(&self, path: &std::path::Path) -> bool {
        self.is_build_file(path)
            || path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(changes_every_listing)
    }

    /// Drop what the engine and the listing cached about the packages a
    /// change to `path` (created, deleted, or a listing file edited) can
    /// change, and add the open files whose lenses it can move to `scope`.
    /// Nothing for a path outside the root.
    fn invalidate(&self, path: &std::path::Path, scope: &mut lens::Scope) {
        let Some(rel) = self.root.relative(path) else {
            return;
        };
        self.shared.engine.invalidate_changed(&rel);
        let listing = self.backend.context.listing();
        let name = rel.rsplit_once('/').map_or(rel.as_str(), |(_, n)| n);
        if changes_every_listing(name) {
            // The engine knows the config file, not this plugin's modules.
            self.shared.engine.invalidate_all_packages();
            listing.clear();
            scope.everything();
        } else {
            listing.saved(&handlers::pkg_of(&self.shared.root, path));
            scope.changed(&rel);
        }
    }

    /// The lenses of the open files `scope` holds resolve again, and the
    /// client is asked to fetch them once they land.
    fn invalidate_lenses(&self, scope: &lens::Scope) {
        if let Some(lenses) = &self.lenses {
            lenses.invalidate(scope);
        }
    }

    /// `workspace/didChangeWatchedFiles`: a file created or deleted anywhere
    /// can change its package's listing (a new `_test.go`); a change to an
    /// existing one only when it is a BUILD, `.star` or config file. Files
    /// under a hidden directory (`.git`, `.heph`, `.devenv`…) are ignored:
    /// a build writes thousands there, and no package lives in one.
    fn files_changed(&mut self, changes: Vec<lsp_types::FileEvent>) {
        let mut scope = lens::Scope::default();
        for change in changes {
            let Some(path) = uri_to_file_path(&change.uri) else {
                continue;
            };
            // Before the filters below: a plugin may live outside the root,
            // or under a hidden directory.
            self.note_engine_change(&path);
            let Some(rel) = self.root.relative(&path) else {
                continue;
            };
            let hidden = rel
                .rsplit_once('/')
                .is_some_and(|(dir, _)| dir.split('/').any(|d| d.starts_with('.')));
            if hidden
                || (change.typ == lsp_types::FileChangeType::CHANGED
                    && !self.changes_listing(&path))
            {
                continue;
            }
            self.invalidate(&path, &mut scope);
        }
        self.invalidate_lenses(&scope);
    }

    /// `path` changed on disk: when it is one of the engine's local plugin
    /// files, or the root's config file, the engine is stale. What a plugin
    /// exports was read before the engine's function registry sealed, so
    /// no invalidation reaches it: only a new engine sees the change.
    fn note_engine_change(&mut self, path: &std::path::Path) {
        if self.rebuild.is_none() || self.stale {
            return;
        }
        let config = || {
            self.root
                .relative(path)
                .is_some_and(|rel| hconfig::CONFIG_FILE_NAMES.contains(&rel.as_str()))
        };
        if self.plugin_paths.covers(path) || config() {
            tracing::debug!(path = %path.display(), "lsp: the engine is stale");
            self.stale = true;
        }
    }

    /// Replace the engine with a new one from the factory: the context, the
    /// shared state, the registry snapshot and the lenses' engine move to
    /// it, and every open document is evaluated again against it. A
    /// failure keeps the old engine and says so once; the next change
    /// retries. A request a thread is answering keeps the engine it took.
    fn rebuild_engine(&mut self) {
        self.stale = false;
        let Some(factory) = self.rebuild.clone() else {
            return;
        };
        let started = Instant::now();
        let engine = match factory.build() {
            Ok(engine) => engine,
            Err(e) => {
                let error = format!("{e:#}");
                tracing::error!(
                    %error,
                    "lsp: rebuilding the engine after a plugin change failed; keeping the previous one"
                );
                self.show_message(
                    lsp_types::MessageType::ERROR,
                    format!(
                        "heph: rebuilding the engine after a plugin change failed; answers come from the previous one: {error}"
                    ),
                );
                self.plugin_paths.add_failed(&e);
                self.build_failed = true;
                let errors = plugin_errors::of_failed_build(&e, &self.root.path);
                let files = self.replace_plugin_errors(errors);
                self.publish_plugin_errors(files);
                return;
            }
        };
        // Taken on the loop, which the rebuild blocks anyway: the request
        // that found the engine stale must not answer `providers_loading`.
        let registry = Registry::snapshot(&*engine);
        let progress = self.backend.context.take_progress();
        let ctx = HephLspContext::new(Arc::clone(&engine), self.listing_ttl, progress);
        ctx.set_drivers(registry.driver_source.clone());
        self.build_failed = false;
        let files = self.replace_plugin_errors(registry.plugin_errors.clone());
        self.registry = RegistryState::Ready(Arc::new(registry));
        self.shared = Arc::clone(&ctx.shared);
        self.backend.context = ctx;
        self.plugin_paths = PluginPaths::of(&*engine);
        if let Some(lenses) = &self.lenses {
            lenses.set_engine(engine);
        }
        self.rediagnose_open_documents();
        self.publish_plugin_errors(files);
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "lsp: rebuilt the engine after a plugin or config change"
        );
    }

    /// What is wrong with the plugins as the server starts: why its engine is
    /// a stand-in, or the top levels that fail.
    fn show_first_errors(&mut self) {
        let errors = match self.not_built.take() {
            Some(e) => {
                self.show_message(
                    lsp_types::MessageType::ERROR,
                    format!(
                        "heph: building the engine failed; only the syntax is checked until this is fixed: {e:#}"
                    ),
                );
                plugin_errors::of_failed_build(&e, &self.root.path)
            }
            None => match &self.registry {
                RegistryState::Ready(r) => r.plugin_errors.clone(),
                // Shown once the snapshot lands.
                _ => return,
            },
        };
        let files = self.replace_plugin_errors(errors);
        self.publish_plugin_errors(files);
    }

    /// Replace the plugins' known errors with `errors`. Returns the files whose
    /// diagnostics change: those with an error, and those that had one.
    fn replace_plugin_errors(&mut self, errors: Vec<FileError>) -> Vec<std::path::PathBuf> {
        let mut files: Vec<std::path::PathBuf> =
            self.plugin_errors.drain().map(|(f, _)| f).collect();
        for e in errors {
            let file = e.file.canonicalize().unwrap_or_else(|_| e.file.clone());
            self.plugin_errors
                .entry(file)
                .or_insert_with_key(|file| FileErrors {
                    text: std::fs::read_to_string(file).unwrap_or_default(),
                    errors: Vec::new(),
                })
                .errors
                .push(e);
        }
        files.extend(self.plugin_errors.keys().cloned());
        files.sort();
        files.dedup();
        files
    }

    /// Publish what is known of each of `files`: an open document's own
    /// diagnostics with the plugins' errors among them, any other file's
    /// errors alone (none clears it).
    fn publish_plugin_errors(&mut self, files: Vec<std::path::PathBuf>) {
        for file in files {
            let open = self.documents.iter().find(|(key, _)| {
                matches!(key, LspUri::File(p) if *p == file || p.canonicalize().is_ok_and(|p| p == file))
            });
            match open {
                Some((key, doc)) if !doc.source => {
                    let _parsed = self.diagnose(key, &doc.uri, &doc.text, &doc.tokens, doc.version);
                }
                Some((_, doc)) => {
                    let errors = self.plugin_errors_in(&file, &doc.text);
                    self.publish(doc.uri.clone(), errors, Some(doc.version));
                }
                None => self.publish_closed(&file),
            }
        }
    }

    /// Publish the plugins' errors in `file`, which is not open, under the
    /// path the workspace gives it.
    fn publish_closed(&self, file: &std::path::Path) {
        let in_root = self
            .root
            .canonical
            .as_ref()
            .and_then(|c| file.strip_prefix(c).ok());
        let shown = in_root.map_or_else(|| file.to_path_buf(), |rel| self.root.path.join(rel));
        let Some(uri) = file_path_to_uri(&shown) else {
            return;
        };
        let errors = match self.plugin_errors.get(file) {
            Some(known) => self.plugin_errors_in(file, &known.text),
            None => Vec::new(),
        };
        self.publish(uri, errors, None);
    }

    /// The plugins' errors in `file` (canonical), as diagnostics on `text`;
    /// none when `text` is not what they were found in.
    fn plugin_errors_in(&self, file: &std::path::Path, text: &str) -> Vec<Diagnostic> {
        match self.plugin_errors.get(file) {
            Some(known) if known.text == text => known
                .errors
                .iter()
                .map(|e| {
                    let mut d = e.diagnostic();
                    d.range = self.stock_range(d.range, text);
                    d
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    fn show_message(&self, typ: lsp_types::MessageType, message: String) {
        // The client hung up: the loop sees the closed channel next.
        let _sent = self
            .connection
            .sender
            .send(Message::Notification(Notification::new(
                "window/showMessage".to_string(),
                lsp_types::ShowMessageParams { typ, message },
            )));
    }

    /// The id of the next request heph sends the client.
    fn next_request_id(&mut self) -> RequestId {
        let id = RequestId::from(format!("heph/{}", self.next_request));
        self.next_request += 1;
        id
    }

    /// Ask the client to watch every file under the workspace, so a file
    /// created or deleted outside the editor still refreshes the lenses.
    fn register_watcher(&mut self) {
        let id = self.next_request_id();
        let params = lsp_types::RegistrationParams {
            registrations: vec![lsp_types::Registration {
                id: "heph/watchedFiles".to_string(),
                method: "workspace/didChangeWatchedFiles".to_string(),
                register_options: Some(serde_json::json!({
                    "watchers": [{ "globPattern": "**/*" }],
                })),
            }],
        };
        let _sent = self.connection.sender.send(Message::Request(Request::new(
            id,
            "client/registerCapability".to_string(),
            params,
        )));
    }

    /// Lenses a request was answered without have landed: ask the client to
    /// fetch them again, if it can be asked.
    fn refresh_lenses(&mut self) {
        if !self.lens_refresh {
            return;
        }
        let id = self.next_request_id();
        let _sent = self.connection.sender.send(Message::Request(Request::new(
            id,
            "workspace/codeLens/refresh".to_string(),
            Value::Null,
        )));
    }

    /// `textDocument/codeLens`: one lens per row the resolver gives the open
    /// buffer's text. `[]` for a client that did not opt in, a document
    /// that is not open, or one outside the root.
    fn code_lens(&self, params: lsp_types::CodeLensParams) -> Value {
        let started = Instant::now();
        let Some(lenses) = &self.lenses else {
            return serde_json::json!([]);
        };
        let Some(key) = uri_key(&params.text_document.uri) else {
            return serde_json::json!([]);
        };
        let (LspUri::File(path), Some(doc)) = (&key, self.documents.get(&key)) else {
            return serde_json::json!([]);
        };
        let Some(rel) = self.root.relative(path).filter(|_| !doc.outside_root) else {
            return serde_json::json!([]);
        };
        let rows = lenses.rows(&rel, Arc::<[u8]>::from(Arc::clone(&doc.text)));
        let out: Vec<lsp_types::CodeLens> = rows.iter().filter_map(lens::code_lens).collect();
        tracing::debug!(
            method = "codeLens",
            file = rel,
            answered = out.len(),
            elapsed_us = started.elapsed().as_micros() as u64,
            "lsp: answered"
        );
        serde_json::to_value(out).unwrap_or_else(|_| serde_json::json!([]))
    }

    /// `heph/fileTargets`: `heph inspect file --json` for one file, the open
    /// buffer's text if it is open. The params are checked on the loop; the
    /// resolution, which can list cold packages, runs on a thread that sends
    /// the response itself (`None` here).
    fn file_targets(&self, req: Request) -> Option<Response> {
        let params: FileTargetsParams = match parse(&req) {
            Ok(p) => p,
            Err(resp) => return Some(resp),
        };
        let invalid = |message: String| {
            Some(Response::new_err(
                req.id.clone(),
                ErrorCode::InvalidParams as i32,
                message,
            ))
        };
        let uri = params.uri.as_str();
        let Some(path) = uri_to_file_path(&params.uri) else {
            return invalid(format!("`{uri}` is not a local `file:` URI"));
        };
        let Some(file) = self.root.relative(&path) else {
            return invalid(format!(
                "`{}` is outside the heph root `{}`",
                path.display(),
                self.root.path.display()
            ));
        };
        if params.line == Some(0) {
            return invalid("`line` is 1-based: 0 names no line".to_string());
        }
        let text = uri_key(&params.uri)
            .and_then(|k| self.documents.get(&k))
            .map(|d| Arc::<[u8]>::from(Arc::clone(&d.text)));
        let query = FileTargetsQuery {
            file,
            text,
            line: params.line,
            explain: params.explain,
        };
        let engine = Arc::clone(&self.shared.engine);
        let runtime = self.backend.context.runtime().clone();
        let owed = OwedResponse {
            sender: self.connection.sender.clone(),
            id: Some(req.id),
        };
        // If the thread cannot start, std drops the closure, and with it the
        // owed response, which answers `RequestFailed`.
        let spawned = std::thread::Builder::new()
            .name("heph-lsp-file-targets".to_string())
            .spawn(move || {
                let answer = {
                    let _rt = runtime.enter();
                    engine.file_targets(query)
                };
                owed.send(|id| match answer {
                    Ok(answer) => Response::new_ok(id, answer.json),
                    Err(FileTargetsError::Refused(why)) => {
                        Response::new_err(id, ErrorCode::InvalidParams as i32, why)
                    }
                    Err(FileTargetsError::Failed(e)) => {
                        Response::new_err(id, ErrorCode::RequestFailed as i32, format!("{e:#}"))
                    }
                });
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "lsp: starting a heph/fileTargets thread failed");
        }
        None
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
        // The plugins' errors, each in place of what the parse alone says of
        // the same spot.
        if !self.plugin_errors.is_empty()
            && let LspUri::File(path) = key
        {
            let file = path.canonicalize().unwrap_or_else(|_| path.clone());
            let errors = self.plugin_errors_in(&file, text);
            diagnostics.retain(|d| !errors.iter().any(|e| e.range.start == d.range.start));
            diagnostics.extend(errors);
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
            .filter(|(_, doc)| !doc.source)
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
        let source = self.documents.remove(&key).is_some_and(|d| d.source);
        if let (Some(lenses), LspUri::File(path)) = (&self.lenses, &key)
            && let Some(rel) = self.root.relative(path)
        {
            lenses.forget(&rel);
        }
        if source {
            // Never parsed nor diagnosed: nothing else to drop.
            return;
        }
        self.backend.close(&key);
        self.shared.remove(&key);
        // Its own diagnostics go; a plugin's error in the file does not.
        let mut errors = Vec::new();
        if let LspUri::File(path) = &key
            && let Ok(file) = path.canonicalize()
            && let Some(known) = self.plugin_errors.get(&file)
        {
            errors = self.plugin_errors_in(&file, &known.text);
        }
        self.publish(client_uri, errors, None);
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
                Ok(r) => self.registry_landed(Some(r)),
                Err(crossbeam_channel::TryRecvError::Empty) => return None,
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.registry_landed(None),
            }
        }
        match &self.registry {
            RegistryState::Ready(r) => Some(Arc::clone(r)),
            _ => None,
        }
    }

    /// The snapshot is there (`None`: its thread died): the open documents
    /// are diagnosed again with it, and the plugins' errors shown.
    fn registry_landed(&mut self, registry: Option<Registry>) {
        let Some(r) = registry else {
            self.registry = RegistryState::Failed;
            return;
        };
        self.backend.context.set_drivers(r.driver_source.clone());
        let errors = r.plugin_errors.clone();
        self.registry = RegistryState::Ready(Arc::new(r));
        self.rediagnose_open_documents();
        // After a failed build, the errors shown are the build's. They are
        // newer than this snapshot, which is of the engine before it.
        if !self.build_failed {
            let files = self.replace_plugin_errors(errors);
            self.publish_plugin_errors(files);
        }
    }

    /// The text of `uri`: the open document's, else the file on disk.
    fn text_of(&self, uri: &LspUri) -> Option<Cow<'_, str>> {
        match self.documents.get(uri) {
            Some(doc) => Some(Cow::Borrowed(&*doc.text)),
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
        // A source file has no Starlark site: every request answers empty.
        let doc = self.documents.get(&key).filter(|d| !d.source)?;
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
            // Signature help reads the sealed function registry, not the
            // snapshot: it answers while the snapshot loads.
            Resolution {
                call_arg: resolution.call_arg,
                ..Resolution::none(site::Reason::ProvidersLoading)
            }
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
                // A field's literals come from the registry. Until it lands,
                // the site resolves to `none` (see `locate`), so without a
                // registry this branch only passes the stock answer on.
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
            Site::None | Site::ArgKey { .. } => self.stock_hover(params, &located, reg),
            // A target's `name` shows its doc; any other field value is the
            // stock hover's.
            Site::FieldValue { .. } => self
                .with_ctx(&located.key, reg, |ctx| handlers::name_hover(site, ctx))
                .flatten()
                .or_else(|| self.stock_hover(params, &located, reg)),
            _ => self
                .with_ctx(&located.key, reg, |ctx| handlers::hover(site, ctx))
                .flatten(),
        };
        self.log("hover", &located, usize::from(hover.is_some()), started);
        hover.map_or(Value::Null, |h| {
            serde_json::to_value(h).unwrap_or(Value::Null)
        })
    }

    /// Signature help: heph's answer only, from the resolution's `call_arg`
    /// and the sealed function registry (there is no stock answer).
    fn signature_help(&mut self, params: lsp_types::SignatureHelpParams) -> Value {
        let started = Instant::now();
        let pos = params.text_document_position_params;
        let Some(located) = self.locate(&pos.text_document.uri, pos.position) else {
            return Value::Null;
        };
        let help = located.resolution.call_arg.as_ref().and_then(|call| {
            handlers::signature_help(call, &self.shared.engine.function_registry(), self.encoding)
        });
        self.log(
            "signatureHelp",
            &located,
            usize::from(help.is_some()),
            started,
        );
        help.map_or(Value::Null, |h| {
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
                    let metas = self.backend.context.target_metas(&pkg);
                    symbols.extend(symbols::listed_container(&index, &pkg, &listed, &metas));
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
    /// parent), as `{ package, targets: ["//pkg:name", …], rows: [{ addr,
    /// title, doc }, …] }`, both sorted by address. `title` and `doc` read as
    /// a `heph/fileTargets` row's do. The package need not have a BUILD file.
    /// A URI that names no package under the root is `InvalidParams`; a
    /// listing that fails is an error, never an empty list. See
    /// `docs/LSP.md`, "Custom requests".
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
        let listed = self
            .backend
            .context
            .listing()
            .listed(&package)
            .map_err(|e| {
                Response::new_err(
                    req.id.clone(),
                    ErrorCode::RequestFailed as i32,
                    format!("listing //{package}: {e:#}"),
                )
            })?;
        let targets: Vec<String> = listed
            .names
            .iter()
            .map(|n| format!("//{package}:{n}"))
            .collect();
        let rows: Vec<Value> = listed
            .names
            .iter()
            .zip(&targets)
            .map(|(name, addr)| {
                let meta = listed.metas.get(name).map(|m| &**m);
                let body = meta
                    .and_then(|m| m.doc.as_ref())
                    .map(|d| &**d.body())
                    .filter(|body| !body.is_empty());
                serde_json::json!({
                    "addr": addr,
                    "title": TargetMeta::title(meta, name),
                    "doc": body,
                })
            })
            .collect();
        Ok(serde_json::json!({ "package": package, "targets": targets, "rows": rows }))
    }

    /// Move the session progress items the client shows to `view`.
    fn show_sessions(&mut self, view: super::sessions::SessionView) {
        let next_request = &mut self.next_request;
        let messages = self.session_progress.update(view, || {
            let id = RequestId::from(format!("heph/{next_request}"));
            *next_request += 1;
            id
        });
        for msg in messages {
            // The client hung up: the loop sees the closed channel next.
            let _sent = self.connection.sender.send(msg);
        }
    }

    /// `heph/sessions`: the rows of `heph session list --json` for this
    /// workspace.
    fn list_sessions(&self, req: &Request) -> Result<Value, Response> {
        let Some((sessions, session_root)) = &self.sessions else {
            return Ok(Value::Array(Vec::new()));
        };
        sessions.list(session_root).map(Value::Array).map_err(|e| {
            Response::new_err(
                req.id.clone(),
                ErrorCode::InternalError as i32,
                format!("listing sessions: {e:#}"),
            )
        })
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
        let Some(doc) = self.documents.get(&key).filter(|d| !d.source) else {
            return Value::Null;
        };
        let name = key.path().to_string_lossy().into_owned();
        handlers::format(&name, &doc.text, &*self.shared.engine, self.encoding)
    }
}
