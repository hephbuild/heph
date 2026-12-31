//! heph's [`LspContext`] implementation. It gives `starlark_lsp` heph's globals,
//! so the builtins complete and hover. It resolves `load()` paths and
//! target-address string literals, and completes target addresses, which it lists
//! through the engine ([`super::listing`]). When it evaluates an opened buffer,
//! it also fills the per-document index that the server uses for the document
//! symbols and driver-schema completion.

use super::handlers::pkg_of;
use super::index::{DocIndex, SharedState};
use super::listing::{Listing, Progress};
use crate::pluginbuildfile::provider::{DriverSource, PackageList};
use crate::pluginbuildfile::run_file::{
    BuildFileLoader, build_globals, eval_parsed, eval_source, resolve_load_target,
};
use crate::pluginbuildfile::scripted;
use crate::pluginbuildfile::types::DriverKwargs;
use hplugin::function::FunctionRegistry;
use hplugin::lsp::LspEngine;
use starlark::docs::DocModule;
use starlark::environment::Globals;
use starlark::errors::EvalMessage;
use starlark::syntax::AstModule;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use vendored_starlark_lsp::completion::{StringCompletionResult, StringCompletionType};
use vendored_starlark_lsp::error::eval_message_to_lsp_diagnostic;
use vendored_starlark_lsp::server::{LspContext, LspEvalResult, LspUri, StringLiteralResult};
use vendored_starlark_lsp::uri::file_path_to_uri;

pub(crate) struct HephLspContext {
    root: PathBuf,
    registry: Arc<FunctionRegistry>,
    /// Docs for the heph globals; drives `starlark_lsp`'s builtin completion/hover.
    doc_globals: DocModule,
    /// The drivers evaluation sees, and the globals built with them.
    drivers: Mutex<Drivers>,
    /// BUILD-file name patterns, from the buildfile provider's `patterns` config
    /// option (defaulting to `BUILD`). Used for load resolution.
    patterns: Vec<glob::Pattern>,
    /// Packages and targets, as the engine lists them.
    listing: Listing,
    /// The server's runtime, captured at construction (the LSP context is
    /// built on it). An evaluation that reaches the package walk must enter a
    /// runtime, and the loop's thread has none of its own.
    runtime: tokio::runtime::Handle,
    pub(crate) shared: Arc<SharedState>,
}

/// The registered drivers as evaluation sees them (`heph.types.<driver>.Kwargs`),
/// with the Starlark globals built from them.
///
/// There are no drivers until the registry snapshot arrives. Reading the
/// schemas blocks on the engine, and the context is built on the loop's thread,
/// which must not block. The server then gives the context the snapshot's
/// [`DriverSource`] ([`HephLspContext::set_drivers`]) and evaluates every open
/// document again. Before that, a file that names a driver's `Kwargs` does not
/// evaluate, so it gets no provenance.
struct Drivers {
    source: DriverSource,
    /// Lazily built, shared across per-buffer evaluations; replaced with the
    /// source, since globals built before it would lack the `Kwargs`.
    globals: Arc<OnceLock<Globals>>,
}

impl Drivers {
    fn new(source: DriverSource) -> Drivers {
        Drivers {
            source,
            globals: Arc::new(OnceLock::new()),
        }
    }
}

impl HephLspContext {
    /// A context over `engine`, whose listings live for `listing_ttl` and
    /// report `progress`.
    pub(crate) fn new(
        engine: Arc<dyn LspEngine>,
        listing_ttl: Duration,
        progress: Progress,
    ) -> HephLspContext {
        let root = engine.root().to_path_buf();
        let registry = engine.function_registry();
        // Without the driver kwargs, which arrive with the registry snapshot.
        // The stock analysis does not need them: it never answers under
        // `heph.types`, where heph's `plugin_member` site replaces it.
        let doc_globals = build_globals(&registry, &DriverKwargs::default()).documentation();
        let core_members = crate::pluginbuildfile::run_file::heph_core_members(&doc_globals);
        let builtin_hovers = crate::pluginbuildfile::run_file::BuiltinHovers::new(&doc_globals);
        let patterns = buildfile_patterns(&*engine);
        let runtime = tokio::runtime::Handle::current();
        let drivers = Drivers::new(DriverSource::default());
        let listing = Listing::new(Arc::clone(&engine), runtime.clone(), listing_ttl, progress);
        let shared = SharedState::new(
            engine,
            root.clone(),
            patterns.clone(),
            core_members,
            builtin_hovers,
        );
        HephLspContext {
            root,
            registry,
            doc_globals,
            drivers: Mutex::new(drivers),
            patterns,
            listing,
            runtime,
            shared,
        }
    }

    /// The documentation of the global `name` (a builtin), if it has any.
    pub(crate) fn doc_global(&self, name: &str) -> Option<&starlark::docs::DocItem> {
        self.doc_globals.members.get(name)
    }

    /// The listing: its progress takes each request's token, and a save
    /// drops its cache for the saved document's package.
    pub(crate) fn listing(&self) -> &Listing {
        &self.listing
    }

    /// The listing's progress, for the context that replaces this one
    /// (the server rebuilt its engine).
    pub(crate) fn take_progress(&mut self) -> Progress {
        self.listing.take_progress()
    }

    /// Evaluate with `source`'s drivers from this call on. The server calls it
    /// when the registry snapshot arrives. It drops the globals built without
    /// the drivers, because a file that names a driver's `Kwargs` does not
    /// evaluate with those.
    pub(crate) fn set_drivers(&self, source: DriverSource) {
        *self.drivers.lock().expect("drivers lock") = Drivers::new(source);
    }

    /// The 0-based line in `file` of the outermost call that declared target
    /// `name` when `text` (that file's contents) is evaluated as package
    /// `pkg`: `tool("go")` for a target a helper declares, the `target(` call
    /// for a direct one. `None` when the file does not evaluate or declares no
    /// such target. Evaluation only enriches the answer: the caller falls back
    /// to reading the tokens.
    pub(crate) fn declaring_line(
        &self,
        file: &Path,
        text: String,
        pkg: &str,
        name: &str,
    ) -> Option<u32> {
        let filename = file.to_string_lossy();
        // A helper loaded from another file may reach the package walk
        // (`heph.core.packages()`), whose `hcore::blocking::run` needs a
        // runtime context; the loop's thread has none of its own.
        let _rt = self.runtime.enter();
        let result = eval_source(&filename, text, pkg, &self.loader()).ok()?;
        let target = result.targets().iter().find(|t| t.name == name)?;
        // The call stack is outermost first, so the first frame in this file
        // is the call the package itself made.
        target
            .provenance
            .iter()
            .find(|f| f.file == filename)
            .map(|f| f.line_start.saturating_sub(1))
    }

    fn loader(&self) -> BuildFileLoader {
        let (kwargs, globals) = {
            let drivers = self.drivers.lock().expect("drivers lock");
            (
                // A fixed source never fails. If it did, evaluation would see
                // no driver.
                drivers
                    .source
                    .kwargs()
                    .unwrap_or_else(|_| DriverKwargs::empty()),
                Arc::clone(&drivers.globals),
            )
        };
        let walker = Arc::new(hwalk::CachedWalker::disabled());
        BuildFileLoader::new(
            self.root.clone(),
            self.patterns.clone(),
            // Fresh per-call caches: the open buffer may differ from disk, so the
            // main file must never be served from a stale cache.
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::clone(&self.registry),
            kwargs,
            globals,
            Arc::clone(&walker),
            // Fresh package list per call: with one list for the whole session, a
            // new package would never appear in the editor. Within one buffer
            // evaluation the list still saves repeated walks.
            //
            // This list prunes only `.git`, and the build's list prunes the
            // configured `fs.skip` too. So the editor can see packages that the
            // build does not. The two never share a list.
            //
            // The `.git` prune is required for correctness. The name of a ref file
            // is the raw bytes of the branch name, so `git checkout -b $'\xe9'`
            // puts a name in `.git/refs/heads` that the walker refuses. A walk of
            // `.git` would then fail the whole package list and every completion,
            // over a file that no build reads.
            Arc::new(PackageList::new(
                self.root.clone(),
                self.patterns.clone(),
                Arc::new(hwalk::Ignore::git_only()),
                walker,
            )),
            Arc::default(),
        )
    }

    /// Package names beginning with `prefix` (no leading `//`), from every
    /// provider.
    pub(crate) fn list_packages(&self, prefix: &str) -> Vec<String> {
        self.listing.packages(prefix)
    }

    /// Target names in `package`, from every provider.
    pub(crate) fn list_targets(&self, package: &str) -> Vec<String> {
        self.listing.targets(package).to_vec()
    }

    /// The metas of the targets listed in `package`, by name, from the same
    /// listing as [`Self::list_targets`].
    pub(crate) fn target_metas(&self, package: &str) -> super::listing::Metas {
        self.listing.metas(package)
    }

    /// The runtime engine calls are made in.
    pub(crate) fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// The on-disk BUILD file URL for a package.
    fn build_file_url(&self, package: &str) -> Option<LspUri> {
        let path = first_build_file(&self.root.join(package), &self.patterns)?;
        file_path_to_uri(&path).and_then(|u| LspUri::try_from(u).ok())
    }
}

/// First file in `dir` whose name matches one of `patterns` (handles literal
/// names like `BUILD` and globs like `*.BUILD`). Used to resolve a package /
/// `load("//pkg", …)` directory to its actual BUILD file.
fn first_build_file(dir: &Path, patterns: &[glob::Pattern]) -> Option<PathBuf> {
    crate::pluginbuildfile::provider::build_files_in_dir(dir, patterns)
        .into_iter()
        .next()
}

/// BUILD-file name patterns from the workspace's buildfile-provider config,
/// mirroring what the engine's provider uses. Falls back to the shared defaults
/// when the config is absent, lists no patterns, or none compile.
fn buildfile_patterns(engine: &dyn LspEngine) -> Vec<glob::Pattern> {
    let opts = engine.provider_options("buildfile");
    crate::pluginbuildfile::provider::build_file_patterns_from_options(&opts)
        .unwrap_or_else(|_| crate::pluginbuildfile::provider::default_build_file_patterns())
}

impl LspContext for HephLspContext {
    fn parse_file_with_contents(&self, uri: &LspUri, content: String) -> LspEvalResult {
        let path = match uri {
            LspUri::File(p) | LspUri::Starlark(p) => p.clone(),
            _ => return LspEvalResult::default(),
        };
        let filename = path.to_string_lossy().to_string();
        // An open document's parse comes with the tokens the loop just built. A
        // file read from disk for the stock analysis (for example a loaded file)
        // comes without tokens and gets only an AST: no index, no overlay and no
        // evaluation. So memory use depends only on the open documents.
        let staged = self.shared.take_tokens(uri);

        // Parse the AST for the stock analysis (symbols, hover, goto); parse
        // errors become diagnostics.
        let ast = match AstModule::parse(&filename, content.clone(), &hxstarlark_fmt::DIALECT) {
            Ok(ast) => ast,
            Err(e) => {
                if staged.is_some() {
                    self.shared
                        .set_index(uri.clone(), DocIndex::unevaluated(content));
                }
                return LspEvalResult {
                    diagnostics: vec![eval_message_to_lsp_diagnostic(EvalMessage::from_error(
                        &path, &e,
                    ))],
                    ast: None,
                };
            }
        };
        let Some(tokens) = staged else {
            return LspEvalResult {
                diagnostics: Vec::new(),
                ast: Some(ast),
            };
        };

        // The name sets the resolver overlays on the tokens. They are kept until
        // the next good parse replaces them.
        let overlay = super::site::overlay_of(&ast);

        // Static validation of `target` / `provider_state` keyword arguments
        // against the engine's schemas. An unknown key or a wrong type becomes a
        // diagnostic. It reads the parsed AST, so it needs no full evaluation.
        // Shadowing and driver selection come from the resolver's helpers.
        let doc = super::site::Doc {
            text: &content,
            tokens: &tokens,
            overlay: Some(&overlay),
            ast: super::site::AstState::Current,
        };
        let mut diagnostics = super::diagnostics::validate(&ast, &doc, &*self.shared.engine);
        self.shared.set_overlay(uri.clone(), overlay);

        // Evaluate to fill the provenance / driver index. The evaluation may fail:
        // the buffer can be half typed, or one unknown key on a macro call fails
        // the whole file. Then there is no provenance, but the source and its
        // `load(...)` imports stay, so completion, hover and goto-definition keep
        // working. Evaluation errors are not diagnostics, because there would be
        // too many while the user types. The one exception is a call that fails
        // inside a Starlark plugin, whose code is not in this file.
        //
        // The module of a Starlark plugin is not evaluated, because it is not a
        // workspace file. Its loads would resolve against the workspace, and its
        // top level declares nothing.
        let pkg = pkg_of(&self.root, &path);
        let plugin_module = scripted::module_at(&self.registry, &path).is_some();
        let evaluated = (!plugin_module).then(|| eval_parsed(ast.clone(), &pkg, &self.loader()));
        if let Some(Ok(result)) = evaluated {
            self.shared.set_index(
                uri.clone(),
                DocIndex::build(&result, &pkg, &filename, content),
            );
        } else {
            if let Some(Err(e)) = &evaluated {
                diagnostics.extend(super::plugin_errors::of_call(e, &self.registry, &filename));
            }
            self.shared
                .set_index(uri.clone(), DocIndex::unevaluated(content));
        }

        LspEvalResult {
            diagnostics,
            ast: Some(ast),
        }
    }

    fn resolve_load(
        &self,
        path: &str,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<LspUri, String> {
        // In a Starlark plugin's module, `//` is the plugin root and a load
        // reaches the plugin's own files, as the host resolves it.
        if let LspUri::File(p) = current_file
            && let Some((plugin, current)) = scripted::module_at(&self.registry, p)
        {
            let file = plugin
                .load_file(current, path)
                .ok_or_else(|| format!("plugin {:?} has no module {path}", plugin.name()))?;
            let uri = file_path_to_uri(&file).ok_or_else(|| "non-file load path".to_string())?;
            return LspUri::try_from(uri).map_err(|e| e.to_string());
        }
        // Resolve exactly as the buildfile loader does (`//pkg`, `//pkg/x.BUILD`,
        // `./rel`, `../rel`), so loaded symbols point at the same file heph reads.
        let current_pkg = match current_file {
            LspUri::File(p) => pkg_of(&self.root, p),
            _ => String::new(),
        };
        let resolved =
            resolve_load_target(&self.root, &current_pkg, path).map_err(|e| e.to_string())?;
        // `load("//pkg", …)` targets a directory: resolve to its BUILD file so the
        // file can be parsed for its exported symbols.
        let file = if resolved.is_dir() {
            first_build_file(&resolved, &self.patterns)
                .ok_or_else(|| format!("no BUILD file in {}", resolved.display()))?
        } else {
            resolved
        };
        let uri = file_path_to_uri(&file).ok_or_else(|| "non-file load path".to_string())?;
        LspUri::try_from(uri).map_err(|e| e.to_string())
    }

    fn render_as_load(
        &self,
        target: &LspUri,
        _current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<String, String> {
        match target {
            LspUri::File(target_path) => {
                let pkg = pkg_of(&self.root, target_path);
                let file = target_path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                Ok(format!("//{pkg}:{file}"))
            }
            _ => Err("can only render file:// load paths".to_string()),
        }
    }

    fn resolve_string_literal(
        &self,
        literal: &str,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<Option<StringLiteralResult>, String> {
        // Goto-definition on a target address: `//pkg:name` (absolute) or `:name`
        // (relative to the current file's package). Jump to the package's BUILD
        // file. Non-address strings resolve to nothing.
        let package = if let Some(rest) = literal.strip_prefix("//") {
            rest.split_once(':').map(|(p, _)| p.to_string())
        } else if let Some(_name) = literal.strip_prefix(':') {
            match current_file {
                LspUri::File(p) => Some(pkg_of(&self.root, p)),
                _ => None,
            }
        } else {
            None
        };

        Ok(package.and_then(|pkg| {
            self.build_file_url(&pkg).map(|uri| StringLiteralResult {
                uri,
                location_finder: None,
            })
        }))
    }

    fn get_load_contents(&self, uri: &LspUri) -> Result<Option<String>, String> {
        match uri {
            LspUri::File(p) => Ok(std::fs::read_to_string(p).ok()),
            _ => Ok(None),
        }
    }

    fn get_environment(&self, _uri: &LspUri) -> DocModule {
        self.doc_globals.clone()
    }

    fn get_uri_for_global_symbol(
        &self,
        _current_file: &LspUri,
        _symbol: &str,
    ) -> Result<Option<LspUri>, String> {
        Ok(None)
    }

    fn get_string_completion_options(
        &self,
        _document_uri: &LspUri,
        kind: StringCompletionType,
        current_value: &str,
        _workspace_root: Option<&Path>,
    ) -> Result<Vec<StringCompletionResult>, String> {
        // The first argument of a `load(...)`: complete package paths (`//pkg`),
        // which heph resolves to that package's BUILD file.
        if matches!(kind, StringCompletionType::LoadPath) {
            let prefix = current_value.strip_prefix("//").unwrap_or("");
            return Ok(self
                .list_packages(prefix)
                .into_iter()
                .filter(|p| !p.is_empty())
                .map(|pkg| StringCompletionResult {
                    value: format!("//{pkg}"),
                    insert_text: None,
                    insert_text_offset: 0,
                    kind: lsp_types::CompletionItemKind::MODULE,
                })
                .collect());
        }

        let Some(rest) = current_value.strip_prefix("//") else {
            return Ok(vec![]);
        };

        let results = match rest.split_once(':') {
            // After the colon: complete target names in the (typed) package.
            Some((pkg, name_prefix)) => self
                .list_targets(pkg)
                .into_iter()
                .filter(|n| n.starts_with(name_prefix))
                .map(|name| StringCompletionResult {
                    value: format!("//{pkg}:{name}"),
                    insert_text: None,
                    insert_text_offset: 0,
                    kind: lsp_types::CompletionItemKind::VALUE,
                })
                .collect(),
            // Before the colon: complete package names.
            None => self
                .list_packages(rest)
                .into_iter()
                .map(|pkg| StringCompletionResult {
                    value: format!("//{pkg}"),
                    insert_text: None,
                    insert_text_offset: 0,
                    kind: lsp_types::CompletionItemKind::MODULE,
                })
                .collect(),
        };
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::{HephLspContext, LspContext as _, first_build_file};
    use hplugin::config::Options;
    use hplugin::driver::DriverSchema;
    use hplugin::function::FunctionRegistry;
    use hplugin::lsp::LspEngine;
    use hplugin::provider::StateSchema;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// Minimal `LspEngine` over a workspace root. Its package listing needs
    /// a runtime entered, as the engine's walk does (it spawns on one).
    struct FakeEngine {
        root: PathBuf,
    }

    fn context(rt: &tokio::runtime::Runtime, root: &Path) -> HephLspContext {
        // Built inside a runtime, as the real server does: it captures
        // `Handle::current()`.
        rt.block_on(async {
            HephLspContext::new(
                Arc::new(FakeEngine {
                    root: root.to_path_buf(),
                }),
                super::super::listing::LISTING_TTL,
                super::super::listing::Progress::off(),
            )
        })
    }

    impl LspEngine for FakeEngine {
        fn root(&self) -> &Path {
            &self.root
        }
        fn function_registry(&self) -> Arc<FunctionRegistry> {
            Arc::default()
        }
        fn driver_schema(&self, _name: &str) -> Option<DriverSchema> {
            None
        }
        fn driver_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_state_schema(&self, _name: &str) -> Option<StateSchema> {
            None
        }
        fn provider_options(&self, _name: &str) -> Options {
            Options::default()
        }
        fn list_packages(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            // What the engine's walk needs: `spawn_blocking` panics with
            // "there is no reactor running" without a runtime entered.
            let _handle = tokio::runtime::Handle::current();
            Ok(["mypkg".to_string()]
                .into_iter()
                .filter(|p| p.starts_with(prefix))
                .collect())
        }
        fn list_targets(&self, _package: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// The LSP's listing calls must work from its own request thread, which has
    /// no ambient tokio runtime.
    ///
    /// The engine's listing walks the workspace, which spawns on a runtime
    /// (`hcore::blocking::run`, `Engine::query`'s per-package tasks), and the
    /// loop runs on a plain `std::thread`. So `HephLspContext` captures the
    /// server's `Handle` at construction, and the listing enters it around
    /// each engine call.
    ///
    /// The test calls from a thread spawned outside the runtime, so the captured
    /// handle is the only runtime it can use. Without the `enter()`, this
    /// panics.
    #[test]
    fn listing_works_from_a_thread_with_no_ambient_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let ctx = context(&rt, dir.path());

        let packages = std::thread::spawn(move || ctx.list_packages(""))
            .join()
            .expect("the listing thread must not panic for want of a runtime");
        assert_eq!(packages, ["mypkg"], "the listing must reach the LSP caller");
    }

    /// Goto-definition must work in a buffer the engine refuses to evaluate.
    ///
    /// An unknown key on a macro call is an evaluation error, and the index of a
    /// failed evaluation has no provenance. Cross-file goto-definition uses the
    /// `load(...)` imports, which come from the parse, so they must still be
    /// there. The user needs goto-definition most while fixing the error.
    #[test]
    fn loaded_symbols_survive_a_buffer_that_fails_to_evaluate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let ctx = context(&rt, dir.path());

        // `//lib` does not exist, so the load fails, and the whole evaluation
        // with it, as for any other error in the file.
        let content = "load(\"//lib\", \"make_name\")\n\ntarget(name = make_name(\"t\"))\n";
        let uri = super::LspUri::File(dir.path().join("BUILD"));
        // An open document: the loop stages its tokens before the parse.
        ctx.shared
            .stage_tokens(uri.clone(), Arc::new(super::super::lex::lex(content)));
        let result = ctx.parse_file_with_contents(&uri, content.to_string());
        assert!(
            result.ast.is_some(),
            "the buffer parses; only evaluation fails"
        );

        let index = ctx.shared.index(&uri).expect("index");
        assert!(
            index.declaring_calls.is_empty(),
            "a failed eval yields no provenance"
        );
        // The loaded names come from the parse, not the evaluation.
        let overlay = ctx.shared.overlay(&uri).expect("overlay");
        assert_eq!(
            overlay.loaded.get("make_name"),
            Some(&("//lib".to_string(), "make_name".to_string())),
            "the loaded symbol must still resolve for goto-definition"
        );
    }

    #[test]
    fn first_build_file_matches_literal_and_glob_patterns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        std::fs::write(dir.path().join("pkg.BUILD"), "").unwrap();

        // Glob pattern resolves the `*.BUILD` file (not the .txt).
        let glob = vec![glob::Pattern::new("*.BUILD").unwrap()];
        let found = first_build_file(dir.path(), &glob).unwrap();
        assert_eq!(found.file_name().unwrap(), "pkg.BUILD");

        // A literal pattern that doesn't match anything → None.
        let literal = vec![glob::Pattern::new("BUILD").unwrap()];
        assert!(first_build_file(dir.path(), &literal).is_none());

        // Missing directory → None, not a panic.
        assert!(first_build_file(&dir.path().join("nope"), &glob).is_none());
    }
}
