//! The engine that a server uses while its own does not build. It knows the
//! root and nothing else. With it, the editor keeps its server, which still
//! checks the syntax and shows the errors. The first build that succeeds
//! replaces it.

use hplugin::config::Options;
use hplugin::driver::DriverSchema;
use hplugin::function::FunctionRegistry;
use hplugin::lsp::LspEngine;
use hplugin::provider::StateSchema;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) struct StandIn {
    pub(super) root: PathBuf,
}

impl LspEngine for StandIn {
    fn root(&self) -> &Path {
        &self.root
    }
    fn function_registry(&self) -> Arc<FunctionRegistry> {
        Arc::default()
    }
    fn driver_schema(&self, _: &str) -> Option<DriverSchema> {
        None
    }
    fn driver_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn provider_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn provider_state_schema(&self, _: &str) -> Option<StateSchema> {
        None
    }
    fn provider_options(&self, _: &str) -> Options {
        Options::default()
    }
    fn list_packages(&self, _: &str) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("the engine is not built")
    }
    fn list_targets(&self, _: &str) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("the engine is not built")
    }
}
