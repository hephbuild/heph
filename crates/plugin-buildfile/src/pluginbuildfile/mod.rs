mod ast;
mod checks;
mod lsp;
mod matrix;
mod meta;
mod provider;
mod run_file;
/// The `buildfile.starlark` host: Starlark plugins.
pub mod scripted;
mod source_index;
#[cfg(test)]
mod starlark_patch;
mod types;

pub use checks::format::check_verdict as format_check_verdict;
pub use checks::targets::{ChecksOptions, ShadowedCheck, ShadowedChecks};
pub use lsp::{
    EngineFactory as LspEngineFactory, Explanation as LspExplanation, explain as lsp_explain,
    serve_stdio,
};
pub use lsp::{
    FileStamp as SessionFileStamp, LspSession, LspSessions, ManualTimer as LspManualTimer,
    SessionCounts as LspSessionCounts, SessionStat as LspSessionStat,
    SessionTimer as LspSessionTimer, WorkspaceRoot as LspWorkspaceRoot,
};
/// The transport-free LSP loop, for the editor-shaped harness in `tests/lsp.rs`.
#[cfg(feature = "test-support")]
pub use lsp::{RunOptions as LspRunOptions, run as lsp_run, run_with as lsp_run_with};
pub use provider::{
    DEFAULT_INDENT, DriverSource, FormatSettings, Provider, build_file_indent_from_options,
    build_file_patterns_from_options, build_files_in_dir, default_build_file_patterns,
};

use hplugin_runtime::parts::{PluginInit, PluginParts};
use std::sync::Arc;

/// The whole buildfile plugin, from its `options:`, which are decoded once:
///
/// - the provider [`with_checks`](Provider::with_checks);
/// - the drivers that run the check targets it lists (`buildfile.lint_check`,
///   `buildfile.format_check` and `buildfile.format`);
/// - the host `buildfile.starlark`, which runs Starlark plugins' functions.
///
/// [`Provider::new`] and [`Provider::from_options`] alone synthesize no check
/// target.
///
/// The provider records in `shadowed` every check target that a package's own
/// target shadows; the caller keeps a clone to read (`heph validate`).
pub fn plugin_parts(
    init: &PluginInit,
    opts: &hplugin::config::Options,
    shadowed: ShadowedChecks,
) -> anyhow::Result<PluginParts> {
    let checks = ChecksOptions::from_options(opts)?;
    // `heph.<plugin>.<fn>`: the lint driver reads the function names from the
    // same slot the provider digests them from.
    let functions = provider::FunctionSource::Engine(Arc::clone(&init.functions));
    // `heph.types.<driver>.Kwargs`: the driver kwargs too come from one source,
    // built once for both.
    let drivers = provider::DriverSource::engine(Arc::clone(&init.drivers));
    let provider = Provider::from_options(
        init.root.clone(),
        &init.skip_dirs,
        &init.skip_globs,
        opts,
        init.runtime.clone(),
    )?
    .with_walker(Arc::clone(&init.walker))
    .with_functions(Arc::clone(&init.functions))
    .with_drivers(drivers.clone())
    .with_checks(checks)
    .with_shadowed_checks(shadowed);
    let parts = PluginParts::default()
        .with_provider(Box::new(provider))
        .with_adapter(Arc::new(scripted::host::StarlarkHost))?;
    Ok(checks::targets::CheckKind::ALL
        .into_iter()
        .fold(parts, |parts, kind| {
            parts.with_managed_driver(Box::new(checks::drivers::CheckDriver::new(
                kind,
                functions.clone(),
                drivers.clone(),
            )))
        }))
}
