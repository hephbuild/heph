//! The engine as the BUILD-file LSP sees it: [`hplugin::lsp::LspEngine`].
//!
//! A wrapper rather than an impl on [`Engine`] because listing goes through
//! the engine's own discovery, [`Engine::query`] and [`Engine::packages`],
//! and the first of those takes `self: Arc<Self>` while the trait hands out
//! `&self`. The wrapper holds the `Arc`.

use crate::engine::{Discovery, Engine, Gaps};
use anyhow::Context as _;
use futures::TryStreamExt as _;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::function::FunctionRegistry;
use std::path::Path;
use std::sync::Arc;

/// An [`Engine`] served to the BUILD-file LSP (`heph tool build-lsp`).
#[expect(missing_debug_implementations, reason = "Engine has no Debug")]
pub struct EngineLsp {
    engine: Arc<Engine>,
}

impl EngineLsp {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
    }
}

impl hplugin::lsp::LspEngine for EngineLsp {
    fn root(&self) -> &Path {
        self.engine.root()
    }

    fn function_registry(&self) -> Arc<FunctionRegistry> {
        self.engine.function_registry()
    }

    fn driver_schema(&self, name: &str) -> Option<crate::engine::driver::DriverSchema> {
        self.engine.driver_schema(name)
    }

    fn driver_names(&self) -> Vec<String> {
        self.engine.driver_names()
    }

    fn driver_schemas(&self) -> hplugin::driver::DriverSchemas {
        self.engine.sealed_driver_schemas()
    }

    fn provider_names(&self) -> Vec<String> {
        self.engine.state_provider_names()
    }

    fn provider_state_schema(&self, name: &str) -> Option<crate::engine::provider::StateSchema> {
        self.engine.provider_state_schema(name)
    }

    fn provider_options(&self, name: &str) -> hplugin::config::Options {
        self.engine.builtin_options(name)
    }

    /// The package walk `heph query` runs, on a request of its own so every
    /// call sees the workspace as it is now, narrowed to the directory the
    /// prefix names (`tools/he` walks under `tools`).
    fn list_packages(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let dir = prefix.rsplit_once('/').map_or("", |(dir, _)| dir);
        let m = Matcher::PackagePrefix(PkgBuf::from(dir));
        let rs = self.engine.new_state();
        let mut packages = futures::executor::block_on(self.engine.packages(&m, &rs))
            .with_context(|| format!("listing the packages under //{dir}"))?;
        packages.retain(|p| p.starts_with(prefix));
        packages.sort_unstable();
        packages.dedup();
        Ok(packages)
    }

    /// `heph query //<package>:` on a request of its own. A provider that
    /// cannot list the package is skipped, not fatal, as in shell completion:
    /// the other providers' targets are still worth offering. The skips are
    /// logged, since they are the only explanation for a short list.
    fn list_targets(&self, package: &str) -> anyhow::Result<Vec<String>> {
        let m = Matcher::Package(PkgBuf::from(package));
        let gaps = Gaps::new(format!("//{package}"));
        let rs = self.engine.new_state();
        let walk = Arc::clone(&self.engine).query(rs, &m, Discovery::KeepGoing(Arc::clone(&gaps)));
        let mut names: Vec<String> =
            futures::executor::block_on(walk.map_ok(|addr| addr.name.clone()).try_collect())
                .with_context(|| format!("listing the targets of //{package}"))?;
        if !gaps.is_empty() {
            tracing::warn!(package, gaps = ?gaps.report(), "lsp: listing skipped a provider");
        }
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// [`Engine::locate_file`]. The LSP's paths are absolute; the root
    /// stands in for a cwd.
    fn locate_file(
        &self,
        path: &Path,
        buffer_present: bool,
    ) -> anyhow::Result<hannotations::actions::LocatedFile> {
        self.engine
            .locate_file(self.engine.root(), path, buffer_present)
    }

    /// [`Engine::file_package_entries`] on a request of its own, so every
    /// call sees the workspace as it is now.
    fn package_entries(
        &self,
        rel: &str,
    ) -> anyhow::Result<Option<hannotations::actions::PackageEntries>> {
        let rs = self.engine.new_state();
        futures::executor::block_on(Arc::clone(&self.engine).file_package_entries(rs, rel))
            .with_context(|| format!("resolving the actions of {rel}"))
    }
}
