//! Evaluating a Starlark plugin's modules: from the ASTs kept at instantiate
//! (I11), under the plugin's globals ([`plugin_globals`]) and a plugin
//! top-level [`Extra`], so nothing at the top level reaches the host (I9).

use super::ScriptedPlugin;
use crate::pluginbuildfile::run_file::{Extra, plugin_globals};
use crate::pluginbuildfile::types::DriverKwargs;
use hplugin::function::FunctionRegistry;
use hplugin::load_error::PluginFileError;
use starlark::codemap::FileSpanRef;
use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::{BeforeStmtFunc, BeforeStmtFuncDyn, Evaluator, FileLoader};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Whether the evaluation should stop: checked before every statement.
pub type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Evaluates every Starlark plugin in `registry` that has not evaluated yet,
/// as its first call would. Evaluation is lazy (a broken plugin fails at its
/// first call); `heph validate` forces it here, so a plugin no BUILD file
/// calls is checked too. One error per plugin that fails, each as a call
/// raises it ([`PluginEvalFailed::into_error`]). A cancellation stops at the
/// plugin it reached, which is the last error.
///
/// `schemas` are the engine's drivers, as the buildfile provider's globals
/// are built from them: the module evaluated here is the one every later
/// call uses.
pub fn evaluate_plugins(
    registry: &FunctionRegistry,
    schemas: &hplugin::driver::DriverSchemas,
    cancel: CancelCheck,
) -> Vec<anyhow::Error> {
    let kwargs = DriverKwargs::from_schemas(schemas);
    let mut errors = Vec::new();
    for plugin in super::plugins(registry) {
        if let Err(e) = plugin.evaluated(registry, &kwargs, &cancel) {
            let cancelled = matches!(e.failure, EvalFailure::Cancelled);
            errors.push(e.into_error());
            if cancelled {
                break;
            }
        }
    }
    errors
}

/// Why a plugin's modules did not evaluate.
#[derive(Debug)]
pub(crate) enum EvalFailure {
    /// The evaluation was cancelled before it finished: not the plugin's
    /// fault, and not reported as a failure of it.
    Cancelled,
    /// The plugin's code failed: `at` is the failing statement's
    /// `@<plugin>/<path>:<line>`, when the error has a span; `file` is the
    /// module it failed in (`@<plugin>/<path>`), the entry's without a span.
    Failed {
        at: Option<String>,
        file: String,
        /// The failing statement in the module's file on disk, for an editor.
        place: Option<Box<PluginFileError>>,
        error: starlark::Error,
    },
}

impl std::fmt::Display for EvalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvalFailure::Cancelled => f.write_str("cancelled"),
            EvalFailure::Failed { error, .. } => write!(f, "{}", error.without_diagnostic()),
        }
    }
}

/// A plugin that failed to evaluate, as its caller reports it: the plugin's
/// fault, never the calling BUILD file's. The root of the error
/// [`into_error`](Self::into_error) raises, so a reader finds it on the
/// chain by its type ([`plugin`](Self::plugin), [`module`](Self::module)).
#[derive(Debug)]
pub struct PluginEvalFailed {
    pub(crate) plugin: String,
    pub(crate) version: String,
    pub(crate) failure: EvalFailure,
}

impl std::fmt::Display for PluginEvalFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            plugin, version, ..
        } = self;
        match &self.failure {
            EvalFailure::Cancelled => {
                write!(f, "evaluating plugin \"{plugin}\" {version}: cancelled")
            }
            EvalFailure::Failed { at, error, .. } => {
                write!(f, "plugin \"{plugin}\" {version} failed to evaluate")?;
                if let Some(at) = at {
                    write!(f, " at {at}")?;
                }
                write!(
                    f,
                    ": {} (this is the plugin, not your BUILD file)",
                    error.without_diagnostic()
                )
            }
        }
    }
}

impl std::error::Error for PluginEvalFailed {}

impl PluginEvalFailed {
    /// The plugin that did not evaluate.
    pub fn plugin(&self) -> &str {
        &self.plugin
    }

    /// The failing statement, `@<plugin>/<path>:<line>`, when the error has
    /// a span.
    pub fn at(&self) -> Option<&str> {
        match &self.failure {
            EvalFailure::Cancelled => None,
            EvalFailure::Failed { at, .. } => at.as_deref(),
        }
    }

    /// The module the evaluation failed in (`@<plugin>/<path>`); `None` for
    /// a cancelled evaluation, which is no failure of the plugin's.
    pub fn module(&self) -> Option<&str> {
        match &self.failure {
            EvalFailure::Cancelled => None,
            EvalFailure::Failed { file, .. } => Some(file),
        }
    }

    /// Why, without the plugin and the place.
    pub(crate) fn reason(&self) -> String {
        self.failure.to_string()
    }

    /// The failing statement in the module's file on disk, for an editor
    /// alone; `None` without a span, or for a module with no file.
    pub(crate) fn place(&self) -> Option<&PluginFileError> {
        match &self.failure {
            EvalFailure::Cancelled => None,
            EvalFailure::Failed { place, .. } => place.as_deref(),
        }
    }

    /// The error a BUILD file's call reports.
    ///
    /// A cancellation is a [`CancelledError`](hplugin::error::CancelledError),
    /// so the engine reads it as one. A failure is the plugin module's: it
    /// carries the spec's message as its [`Diagnostic`] and names the module
    /// as the file that did not evaluate ([`FileEvalFailed`]), so the calling
    /// BUILD file is not blamed, and the engine's culprit registry records
    /// one failure for it however many packages call the plugin in a run
    /// (the "one deduplicated diagnostic per run").
    ///
    /// [`Diagnostic`]: hplugin::diagnostic::Diagnostic
    /// [`FileEvalFailed`]: hplugin::error::FileEvalFailed
    pub(crate) fn into_error(self) -> anyhow::Error {
        use hplugin::diagnostic::{Diagnostic, Stage};
        match &self.failure {
            EvalFailure::Cancelled => {
                anyhow::Error::new(hplugin::error::CancelledError).context(self.to_string())
            }
            EvalFailure::Failed { file, .. } => {
                let file: Arc<str> = Arc::from(file.as_str());
                let d = Diagnostic::new(Stage::Eval, self.to_string()).bounded();
                hcore::hmemoizer::nest(
                    anyhow::Error::new(self)
                        .context(d)
                        .context(hplugin::error::FileEvalFailed { file }),
                )
            }
        }
    }
}

impl ScriptedPlugin {
    /// The entry's frozen module: evaluated on the first call, under
    /// [`plugin_globals`] built from `registry` and `kwargs`. One evaluation
    /// at a time; a failure is not kept, so the next caller evaluates again.
    /// The evaluation waits on no package (I18): its top level declares
    /// nothing and calls no other Starlark plugin.
    pub(crate) fn evaluated(
        &self,
        registry: &FunctionRegistry,
        kwargs: &DriverKwargs,
        cancel: &CancelCheck,
    ) -> Result<&FrozenModule, PluginEvalFailed> {
        self.evaluated.get_or_try_init(|| {
            self.evaluations.fetch_add(1, Ordering::Relaxed);
            let globals = plugin_globals(registry, kwargs, &self.name);
            self.evaluate_modules(&globals, cancel)
                .map_err(|failure| PluginEvalFailed {
                    plugin: self.name.clone(),
                    version: self.version.clone(),
                    failure,
                })
        })
    }

    /// How many evaluations of the plugin's modules started.
    #[cfg(test)]
    pub(crate) fn evaluations(&self) -> usize {
        self.evaluations.load(Ordering::Relaxed)
    }

    /// Evaluates every module the entry reaches, each once, and returns the
    /// entry's frozen module.
    pub(crate) fn evaluate_modules(
        &self,
        globals: &Globals,
        cancel: &CancelCheck,
    ) -> Result<FrozenModule, EvalFailure> {
        let run = Run {
            plugin: self,
            globals,
            cancel,
            done: RefCell::default(),
        };
        run.module(&self.entry).map_err(|error| {
            if error.is_cancelled() {
                return EvalFailure::Cancelled;
            }
            let span = error.span();
            let at = span
                .map(|span| format!("{}:{}", span.filename(), span.resolve_span().begin.line + 1));
            let file = span.map_or_else(
                || super::module_name(&self.name, &self.entry),
                |span| span.filename().to_owned(),
            );
            let place = span.and_then(|span| {
                let on_disk = self.module_named(span.filename())?.file.as_deref()?;
                let message = error.without_diagnostic().to_string();
                Some(Box::new(super::in_file(&self.name, on_disk, span, message)))
            });
            EvalFailure::Failed {
                at,
                file,
                place,
                error,
            }
        })
    }
}

/// One evaluation of a plugin's modules.
struct Run<'a> {
    plugin: &'a ScriptedPlugin,
    globals: &'a Globals,
    cancel: &'a CancelCheck,
    /// Each module evaluated so far, by plugin path: a module two others load
    /// is evaluated once.
    done: RefCell<HashMap<String, FrozenModule>>,
}

impl Run<'_> {
    fn module(&self, path: &str) -> starlark::Result<FrozenModule> {
        if let Some(m) = self.done.borrow().get(path) {
            return Ok(m.clone());
        }
        let parsed = self.plugin.modules.get(path).ok_or_else(|| {
            starlark::Error::new_other(anyhow::anyhow!(
                "plugin \"{}\" has no parsed module {path}",
                self.plugin.name
            ))
        })?;
        let frozen = Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
            let extra = Extra::PluginTop {
                plugin: &self.plugin.name,
            };
            let loader = ModuleLoader { run: self, path };
            let mut eval = Evaluator::new(&module);
            eval.extra = Some(&extra);
            eval.set_loader(&loader);
            eval.before_stmt_for_dap(BeforeStmtFunc::from_dyn(Box::new(Cancel(Arc::clone(
                self.cancel,
            )))));
            eval.eval_module(parsed.ast.clone(), self.globals)?;
            drop(eval);
            module.freeze().map_err(starlark::Error::from)
        })?;
        self.done
            .borrow_mut()
            .insert(path.to_owned(), frozen.clone());
        Ok(frozen)
    }
}

/// The loader of module `path`: a `load()` string as written maps to the
/// plugin path recorded for it at parse, nothing else.
struct ModuleLoader<'a> {
    run: &'a Run<'a>,
    path: &'a str,
}

impl FileLoader for ModuleLoader<'_> {
    fn load(&self, spec: &str) -> starlark::Result<FrozenModule> {
        let target = self
            .run
            .plugin
            .modules
            .get(self.path)
            .and_then(|m| m.loads.iter().find(|(s, _)| s == spec))
            .map(|(_, p)| p.as_str())
            .ok_or_else(|| {
                starlark::Error::new_other(anyhow::anyhow!(
                    "load({spec:?}) of plugin \"{}\" was not resolved at parse",
                    self.run.plugin.name
                ))
            })?;
        self.run.module(target)
    }
}

/// Stops an evaluation before its next statement once cancelled.
struct Cancel(CancelCheck);

impl<'e> BeforeStmtFuncDyn<'e> for Cancel {
    fn call<'v>(
        &mut self,
        _: FileSpanRef,
        _: bool,
        _: &mut Evaluator<'v, '_, 'e>,
    ) -> starlark::Result<()> {
        if (self.0)() {
            return Err(starlark::Error::new_other(Cancelled));
        }
        Ok(())
    }
}

/// The error a cancelled evaluation stops with.
#[derive(Debug)]
pub(crate) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

trait IsCancelled {
    fn is_cancelled(&self) -> bool;
}

impl IsCancelled for starlark::Error {
    fn is_cancelled(&self) -> bool {
        match self.kind() {
            starlark::ErrorKind::Other(e) | starlark::ErrorKind::Native(e) => {
                e.chain().any(|c| c.is::<Cancelled>())
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests;
