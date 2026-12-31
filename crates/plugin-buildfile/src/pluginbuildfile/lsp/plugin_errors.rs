//! A plugin's errors as diagnostics: in the plugin's own file where the error
//! has a place there, else at the plugin's entry in the root's config file;
//! and, for a call that fails inside a plugin's function, at the call.
//!
//! Every place is read off the error's type ([`PluginFileError`],
//! [`PluginsNotLoaded`], a starlark span), never out of its text.

use super::super::run_file::{error_text, starlark_error};
use super::super::scripted::{self, CancelCheck, PluginEvalFailed};
use super::super::types::DriverKwargs;
use hplugin::function::FunctionRegistry;
use hplugin::load_error::{PluginFileError, PluginsNotLoaded};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the evaluation of all the plugins' top levels, to find their
/// errors, may take together. The registry snapshot waits for it. A plugin
/// that is not evaluated in that time shows no error.
const EVALUATE_FOR: Duration = Duration::from_secs(2);

/// An error at a place in a file, open in the editor or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileError {
    pub(super) file: PathBuf,
    /// Lines and columns 0-based, the columns in characters.
    pub(super) range: Range,
    pub(super) message: String,
}

impl FileError {
    fn of(e: &PluginFileError) -> FileError {
        FileError {
            file: e.file.clone(),
            range: Range::new(position(e.begin), position(e.end)),
            message: named(&e.plugin, &e.message),
        }
    }

    pub(super) fn diagnostic(&self) -> Diagnostic {
        diagnostic(self.range, self.message.clone())
    }
}

fn position((line, character): (usize, usize)) -> Position {
    let n = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Position::new(n(line), n(character))
}

/// `message`, after the plugin it is about.
fn named(plugin: &str, message: &str) -> String {
    format!("plugin {plugin:?}: {message}")
}

fn diagnostic(range: Range, message: String) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("heph".to_owned()),
        message,
        ..Default::default()
    }
}

/// Why an engine for the workspace at `root` did not build: each error with a
/// place in a plugin's file there, each other failed entry at its line of the
/// config file, and an error that is no plugin's on the config file's line 1.
pub(super) fn of_failed_build(e: &anyhow::Error, root: &Path) -> Vec<FileError> {
    let config = root.join(hconfig::config_file_name_at(root));
    let mut out: Vec<FileError> = PluginFileError::all(e)
        .into_iter()
        .map(FileError::of)
        .collect();
    if let Some(not_loaded) = PluginsNotLoaded::of(e) {
        let text = std::fs::read_to_string(&config).unwrap_or_default();
        out.extend(not_loaded.entries.iter().filter(|e| !e.in_a_file).map(|e| {
            let at = hconfig::plugin_entry_at(&text, &e.entry);
            FileError {
                file: config.clone(),
                range: at.map_or_else(Range::default, |at| {
                    Range::new(position((at.line, at.begin)), position((at.line, at.end)))
                }),
                // It names the plugin itself.
                message: e.message.clone(),
            }
        }));
    }
    if out.is_empty() {
        out.push(FileError {
            file: config,
            range: Range::default(),
            message: format!("{e:#}"),
        });
    }
    out
}

/// The errors of the plugins whose top level fails. Evaluation is lazy, so an
/// engine builds even with such a plugin. This evaluates what the first call
/// would evaluate.
pub(super) fn of_evaluation(
    registry: &FunctionRegistry,
    kwargs: &DriverKwargs,
    root: &Path,
) -> Vec<FileError> {
    let deadline = Instant::now() + EVALUATE_FOR;
    let cancel: CancelCheck = Arc::new(move || Instant::now() >= deadline);
    let failed = scripted::plugins(registry).filter_map(|plugin| {
        let failed = plugin.evaluated(registry, kwargs, &cancel).err()?;
        if let Some(place) = failed.place() {
            return Some(FileError::of(place));
        }
        // Neither cancelled nor placed: a module with no file on disk.
        failed.module().map(|_module| FileError {
            file: root.join(hconfig::config_file_name_at(root)),
            range: Range::default(),
            message: named(failed.plugin(), &failed.reason()),
        })
    });
    failed.collect()
}

/// The diagnostic of the document `file`'s evaluation error `e`, when it
/// comes from inside a Starlark plugin: on the call in `file` that led there,
/// naming the plugin and its file and line (`@node/src/functions.star:12`).
/// `None` for every other error, which the editor does not show while typing.
pub(super) fn of_call(
    e: &anyhow::Error,
    registry: &FunctionRegistry,
    file: &str,
) -> Option<Diagnostic> {
    let e = starlark_error(e)?;
    let message = match failed_evaluation(e) {
        Some(failed) => {
            let at = failed.at().or(failed.module())?;
            named(failed.plugin(), &format!("{at}: {}", failed.reason()))
        }
        None => {
            let own = e.span()?;
            let plugin = scripted::plugin_named(registry, own.filename())?;
            let line = own.resolve_span().begin.line + 1;
            let text = format!("{}:{line}: {}", own.filename(), error_text(e));
            named(plugin.name(), &text)
        }
    };
    let call = e
        .call_stack()
        .frames
        .iter()
        .rev()
        .filter_map(|f| f.location.as_ref())
        .chain(e.span())
        .find(|at| at.filename() == file)?
        .resolve_span();
    let range = Range::new(
        position((call.begin.line, call.begin.column)),
        position((call.end.line, call.end.column)),
    );
    Some(diagnostic(range, message))
}

/// The plugin whose top level failed, when that is what `e` is.
fn failed_evaluation(e: &starlark::Error) -> Option<&PluginEvalFailed> {
    match e.kind() {
        starlark::ErrorKind::Other(e) | starlark::ErrorKind::Native(e) => {
            hcore::hmemoizer::downcast_chain_ref::<PluginEvalFailed>(e)
        }
        _ => None,
    }
}
