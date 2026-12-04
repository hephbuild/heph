//! The slice of engine behaviour a plugin's language server needs (e.g. the
//! buildfile plugin's BUILD-file LSP), abstracted behind a trait so the server
//! can live in its plugin's crate without depending on the concrete `Engine`.
//! The engine implements this; the server takes `Arc<dyn LspEngine>`.

use crate::config::Options;
use crate::driver::{DriverSchema, DriverSchemas};
use crate::function::FunctionRegistry;
use crate::provider::{StateSchema, TargetMeta};
pub use hattach::{At, Row};
use std::path::Path;
use std::sync::Arc;

pub trait LspEngine: Send + Sync {
    /// Workspace root, for resolving a provider's source-file paths (e.g.
    /// BUILD files).
    fn root(&self) -> &Path;
    /// The engine's sealed plugin-function registry (for completion/hover on
    /// `heph.<plugin>.<fn>`).
    fn function_registry(&self) -> Arc<FunctionRegistry>;
    /// Declared schema for a driver by registry name (for target-kind hovers).
    fn driver_schema(&self, name: &str) -> Option<DriverSchema>;
    /// All registered driver names, sorted (for target-kind completion).
    fn driver_names(&self) -> Vec<String>;
    /// Every registered driver's schema, by name (for
    /// `heph.types.<driver>.Kwargs`). Blocks like [`Self::driver_names`]:
    /// the LSP reads it off its loop, with the rest of the registry snapshot.
    ///
    /// The default derives it from the two methods above; the engine returns
    /// the set it sealed for its plugins, so the editor's `Kwargs` are
    /// evaluation's.
    fn driver_schemas(&self) -> DriverSchemas {
        self.driver_names()
            .into_iter()
            .filter_map(|name| {
                let schema = self.driver_schema(&name)?;
                Some((name, schema))
            })
            .collect()
    }
    /// The registered providers that declare a state schema, sorted (for
    /// `provider_state(provider = "…")` completion).
    fn provider_names(&self) -> Vec<String>;
    /// A provider's state schema by registry name (for state-field completion).
    fn provider_state_schema(&self, name: &str) -> Option<StateSchema>;
    /// The raw `options:` map a provider was configured with (for the LSP to
    /// read e.g. the buildfile provider's filename patterns). Empty if absent.
    fn provider_options(&self, name: &str) -> Options;
    /// Every package any provider lists whose path starts with `prefix` (no
    /// leading `//`; a string prefix, so `li` matches `lib`), sorted and
    /// deduped. A package another provider owns is listed whether or not it
    /// has a BUILD file (for `//` address completion).
    ///
    /// Blocks until the providers have walked the workspace, which can take
    /// seconds. The caller runs it on a thread that has entered a tokio
    /// runtime and is not one of its workers: the walk spawns on it.
    fn list_packages(&self, prefix: &str) -> anyhow::Result<Vec<String>>;
    /// The names of the targets in `package` (no leading `//`) that resolve,
    /// sorted and deduped: what `heph query //<package>:` would print, less
    /// any candidate a provider lists but its `get` declines (for `//pkg:`
    /// completion, the document symbols and `heph/packageTargets`). Costs a
    /// spec resolution per listed target. Reads the files on disk. Same
    /// blocking contract as [`Self::list_packages`].
    fn list_targets(&self, package: &str) -> anyhow::Result<Vec<String>>;
    /// [`Self::list_targets`] with each target's [`TargetMeta`], the one its
    /// provider returned beside the spec (for the doc on hover, completion
    /// and the document symbols). Same cost and blocking contract: the spec
    /// it reads the meta from is the one the listing already resolved.
    ///
    /// The default has no metas: an engine that serves no docs.
    fn list_targets_meta(&self, package: &str) -> anyhow::Result<Vec<ListedTarget>> {
        Ok(self
            .list_targets(package)?
            .into_iter()
            .map(|name| ListedTarget { name, meta: None })
            .collect())
    }
    /// The targets attached to one file: `heph inspect file`'s resolver
    /// (I8), so a lens and the CLI cannot disagree on the same bytes. Blocks
    /// like [`Self::list_targets`], and can take as long as a cold listing
    /// of the file's directory and every ancestor: the LSP calls it off its
    /// loop.
    ///
    /// The default resolves nothing.
    fn file_targets(&self, query: FileTargetsQuery) -> Result<FileTargetsAnswer, FileTargetsError> {
        let _unused = query;
        Err(FileTargetsError::Failed(anyhow::anyhow!(
            "this engine resolves no attached targets"
        )))
    }
    /// The root-relative file `rel` was created, deleted, or (for a BUILD,
    /// `.star` or config file) changed: drop what [`Self::file_targets`]
    /// cached about the packages it can change.
    fn invalidate_changed(&self, rel: &str) {
        let _unused = rel;
    }
    /// Drop everything [`Self::file_targets`] cached.
    fn invalidate_all_packages(&self) {}
}

/// One target [`LspEngine::list_targets_meta`] resolved.
#[derive(Debug, Clone)]
pub struct ListedTarget {
    pub name: String,
    /// `None` when the target declares no `doc`, `params`, `attach` or
    /// `debug`.
    pub meta: Option<Arc<TargetMeta>>,
}

/// What [`LspEngine::file_targets`] resolves.
#[derive(Debug, Clone)]
pub struct FileTargetsQuery {
    /// Relative to the root, `/`-separated.
    pub file: String,
    /// The unsaved buffer, read instead of the file on disk.
    pub text: Option<Arc<[u8]>>,
    /// 1-based: keep the rows this line selects (display only, I9).
    pub line: Option<u32>,
    /// Say why each target did or did not attach.
    pub explain: bool,
}

/// [`LspEngine::file_targets`]'s answer.
#[derive(Debug, Clone)]
pub struct FileTargetsAnswer {
    /// Sorted by `(line, addr)`; each renders with [`row_json`].
    pub rows: Vec<Row>,
    /// The whole answer as `heph inspect file --json` prints it: what
    /// `heph/fileTargets` returns.
    pub json: serde_json::Value,
}

/// Why [`LspEngine::file_targets`] answered nothing.
#[derive(Debug)]
pub enum FileTargetsError {
    /// The path is outside the root, a directory, or missing with no buffer
    /// given: the request's fault (`InvalidParams`).
    Refused(String),
    /// The engine failed (`RequestFailed`).
    Failed(anyhow::Error),
}

impl std::fmt::Display for FileTargetsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for FileTargetsError {}

/// One row as `heph inspect file --json`, `heph/fileTargets` and a lens's
/// `heph.run` argument carry it: the one rendering, so the three cannot
/// differ (I8). Lines are 1-based; an optional field is always present, as
/// `null` when unset. Add fields; never change one.
pub fn row_json(row: &Row) -> serde_json::Value {
    let at = match &row.at {
        At::File => serde_json::json!({
            "kind": "file", "line": null, "end_line": null, "symbol": null,
        }),
        At::Line { line } => serde_json::json!({
            "kind": "line", "line": line, "end_line": null, "symbol": null,
        }),
        At::Symbol {
            line,
            end_line,
            symbol,
        } => serde_json::json!({
            "kind": "symbol", "line": line, "end_line": end_line, "symbol": &**symbol,
        }),
    };
    let debug = row
        .debug
        .as_ref()
        .map(|d| serde_json::json!({ "protocol": &*d.protocol, "port_param": d.port.as_str() }));
    serde_json::json!({
        "addr": row.addr.to_string(),
        "target": {
            "package": row.addr.package.as_str(),
            "name": &row.addr.name,
            "args": &row.addr.args,
        },
        "title": &*row.title,
        "doc": &*row.doc,
        "at": at,
        "argv": &row.argv,
        "cwd": row.cwd.to_string_lossy(),
        "entrypoint": row.entrypoint,
        "cached": row.cached,
        "debug": debug,
    })
}
