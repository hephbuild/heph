//! The slice of engine behaviour a plugin's language server needs (e.g. the
//! buildfile plugin's BUILD-file LSP), abstracted behind a trait so the server
//! can live in its plugin's crate without depending on the concrete `Engine`.
//! The engine implements this; the server takes `Arc<dyn LspEngine>`.

use crate::config::Options;
use crate::driver::{DriverSchema, DriverSchemas};
use crate::function::FunctionRegistry;
use crate::provider::{StateSchema, TargetMeta};
use hattach::EndpointSpec;
pub use hattach::{At, Row};
use hmodel::htaddr::Addr;
use serde::Serialize;
use std::collections::BTreeMap;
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
    /// The targets attached to one file. `heph inspect file` uses the same
    /// resolver, so a lens and the CLI cannot disagree on the same bytes.
    /// Blocks like [`Self::list_targets`], and can take as long as a cold
    /// listing of the file's directory and every ancestor: the LSP calls it
    /// off its loop.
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
    /// cached about its package (every package for the config file). A
    /// caller that knows the file can change every package (a loaded
    /// module) calls [`Self::invalidate_all_packages`] too.
    fn invalidate_changed(&self, rel: &str) {
        let _unused = rel;
    }
    /// Drop everything [`Self::file_targets`] cached.
    fn invalidate_all_packages(&self) {}
    /// The files and directories (absolute) whose change changes what this
    /// engine's plugins are: what they export was read when the engine was
    /// built, so the server builds a new engine when one changes. The
    /// buildfile LSP watches these beside the workspace's config file.
    ///
    /// The default is none: an engine whose plugins cannot change.
    fn local_plugin_paths(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

/// One target [`LspEngine::list_targets_meta`] resolved.
#[derive(Debug, Clone)]
pub struct ListedTarget {
    pub name: String,
    /// `None` when the target declares no `doc`, `params`, `attach` or
    /// `endpoints`.
    pub meta: Option<Arc<TargetMeta>>,
}

/// What [`LspEngine::file_targets`] resolves.
#[derive(Debug, Clone)]
pub struct FileTargetsQuery {
    /// Relative to the root, `/`-separated.
    pub file: String,
    /// The unsaved buffer, read instead of the file on disk.
    pub text: Option<Arc<[u8]>>,
    /// 1-based: keep only the rows this line selects. It decides what is
    /// shown, never what a row runs.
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
/// `heph.run` argument carry it. All three use this one rendering, so they
/// cannot differ. Lines are 1-based; an optional field is always present, as
/// `null` when unset. Add fields; never change one (`inspect file`'s field
/// snapshot pins them).
#[derive(Debug, Clone, Serialize, output_derive::Shape)]
pub struct RowView {
    /// The address the row runs: the listed one, with what the row binds.
    addr: Addr,
    /// The address split up.
    target: RowTarget,
    /// The doc's title, or the target's name when it has no doc.
    title: String,
    /// The doc's body: the lines after its title (which is
    /// [`title`](Self::title)); null when it has none, a one-line doc
    /// included.
    doc: Option<String>,
    /// Where in the file the row sits. Display only: the address alone
    /// decides what runs.
    at: RowAt,
    /// The command to run, ready to exec: `argv[0]` is the heph that answered.
    argv: Vec<String>,
    /// The directory to run it in: the workspace root.
    cwd: String,
    /// Whether the target is an entrypoint: it runs in the caller's
    /// environment, so a pass here does not mean a pass in CI.
    entrypoint: bool,
    /// Whether a run can be a cache hit; `argv` carries `--force` when it can.
    cached: bool,
    /// What the target serves for a client to connect to (a debugger),
    /// sorted by name; empty when it serves nothing.
    endpoints: Vec<EndpointView>,
}

/// [`RowView::target`]: the row's address split up.
#[derive(Debug, Clone, Serialize, output_derive::Shape)]
pub struct RowTarget {
    package: String,
    name: String,
    args: BTreeMap<String, String>,
}

/// [`RowView::at`]: where the row sits in the file.
#[derive(Debug, Clone, Serialize, output_derive::Shape)]
pub struct RowAt {
    kind: AtKind,
    /// 1-based; null for a file row.
    line: Option<u32>,
    /// The last line of a symbol row's range (approximate: up to the line
    /// before the entry's next match); null otherwise.
    end_line: Option<u32>,
    /// What the pattern captured; null unless a symbol row.
    symbol: Option<String>,
}

/// Where a row sits. Variants may be added, never changed or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output_derive::Shape)]
#[serde(rename_all = "snake_case")]
pub enum AtKind {
    File,
    Line,
    Symbol,
}

/// One of `endpoints = {...}`: what a client connects to. Also an entry of
/// `heph query --json`'s `endpoints` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output_derive::Shape)]
pub struct EndpointView {
    /// What `--endpoint <name>=<port>` and `${endpoint:<name>}` name.
    pub name: String,
    /// Opaque to heph: the client maps it to an attach configuration.
    pub protocol: String,
    /// The port a run binds when the client names none; a client picks its
    /// own with `--endpoint <name>=<port>`.
    pub port: u16,
}

impl From<&EndpointSpec> for EndpointView {
    fn from(e: &EndpointSpec) -> Self {
        Self {
            name: e.name.as_str().to_owned(),
            protocol: e.protocol.to_string(),
            port: e.port.get(),
        }
    }
}

impl From<&Row> for RowView {
    fn from(row: &Row) -> Self {
        let at = match &row.at {
            At::File => RowAt {
                kind: AtKind::File,
                line: None,
                end_line: None,
                symbol: None,
            },
            At::Line { line } => RowAt {
                kind: AtKind::Line,
                line: Some(*line),
                end_line: None,
                symbol: None,
            },
            At::Symbol {
                line,
                end_line,
                symbol,
            } => RowAt {
                kind: AtKind::Symbol,
                line: Some(*line),
                end_line: Some(*end_line),
                symbol: Some(symbol.to_string()),
            },
        };
        Self {
            target: RowTarget {
                package: row.addr.package.as_str().to_owned(),
                name: row.addr.name.clone(),
                args: row.addr.args.clone(),
            },
            addr: row.addr.clone(),
            title: row.title.to_string(),
            doc: (!row.doc.is_empty()).then(|| row.doc.to_string()),
            at,
            argv: row.argv.clone(),
            cwd: row.cwd.to_string_lossy().into_owned(),
            entrypoint: row.entrypoint,
            cached: row.cached,
            endpoints: row.endpoints.iter().map(EndpointView::from).collect(),
        }
    }
}

/// `row` as JSON, through [`RowView`]: a lens's `heph.run` argument.
pub fn row_json(row: &Row) -> serde_json::Result<serde_json::Value> {
    serde_json::to_value(RowView::from(row))
}
