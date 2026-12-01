//! The slice of engine behaviour the BUILD-file LSP needs, abstracted behind a
//! trait so the LSP can live in the buildfile plugin crate without depending on
//! the concrete `Engine`. The engine implements this; the LSP takes
//! `Arc<dyn LspEngine>`.

use crate::config::Options;
use crate::driver::{DriverSchema, DriverSchemas};
use crate::function::FunctionRegistry;
use crate::provider::StateSchema;
use std::path::Path;
use std::sync::Arc;

pub trait LspEngine: Send + Sync {
    /// Workspace root, for resolving BUILD-file paths.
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
    /// The names of the targets every provider lists in `package` (no leading
    /// `//`), sorted and deduped: what `heph query //<package>:` would print
    /// (for `//pkg:` completion and the document symbols). Reads the files on
    /// disk. Same blocking contract as [`Self::list_packages`].
    fn list_targets(&self, package: &str) -> anyhow::Result<Vec<String>>;
    /// The actions a file gets (`heph/fileActions`, code lenses): `path`
    /// absolute, `buffer` the open text the symbol scan reads, so an unsaved
    /// file resolves. What `heph inspect file` answers for the file on disk.
    /// Builds nothing. Same blocking contract as [`Self::list_packages`].
    ///
    /// The default has no engine to ask and refuses.
    fn file_actions(
        &self,
        path: &Path,
        buffer: Option<&[u8]>,
    ) -> anyhow::Result<hannotations::actions::FileActions> {
        let _ = buffer;
        anyhow::bail!("{}: this engine resolves no file actions", path.display())
    }
}
