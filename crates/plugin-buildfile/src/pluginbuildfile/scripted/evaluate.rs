//! Evaluating a Starlark plugin's modules: from the ASTs kept at instantiate
//! (I11), under the plugin's globals ([`plugin_globals`]) and a plugin
//! top-level [`Extra`], so nothing at the top level reaches the host (I9).

use super::ScriptedPlugin;
use crate::pluginbuildfile::run_file::{Extra, plugin_globals};
use crate::pluginbuildfile::types::DriverKwargs;
use hplugin::function::FunctionRegistry;
use starlark::codemap::FileSpanRef;
use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::{BeforeStmtFunc, BeforeStmtFuncDyn, Evaluator, FileLoader};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Whether the evaluation should stop: checked before every statement.
pub(crate) type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Why a plugin's modules did not evaluate.
#[derive(Debug)]
pub(crate) enum EvalFailure {
    /// The evaluation was cancelled before it finished: not the plugin's
    /// fault, and not reported as a failure of it.
    Cancelled,
    /// The plugin's code failed: `at` is the failing statement's
    /// `@<plugin>/<path>:<line>`, when the error has a span.
    Failed {
        at: Option<String>,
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
/// fault, never the calling BUILD file's.
#[derive(Debug)]
pub(crate) struct PluginEvalFailed {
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
            EvalFailure::Failed { at, error } => {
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
            let at = error
                .span()
                .map(|span| format!("{}:{}", span.filename(), span.resolve_span().begin.line + 1));
            EvalFailure::Failed { at, error }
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
