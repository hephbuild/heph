//! The engine as the BUILD-file LSP sees it: [`hplugin::lsp::LspEngine`].
//!
//! It is a wrapper that holds an `Arc`, not an impl on [`Engine`]. Listing goes
//! through the engine's own discovery, [`Engine::query`] and
//! [`Engine::packages`]. The first takes `self: Arc<Self>`, while the trait
//! hands out `&self`.

use crate::engine::{Discovery, Engine, FileTargets, FileTargetsRefused, FileView, Gaps};
use anyhow::Context as _;
use futures::TryStreamExt as _;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::function::FunctionRegistry;
use hplugin::lsp::{FileTargetsAnswer, FileTargetsError, FileTargetsQuery, ListedTarget};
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

    /// The package walk that `heph query` runs, narrowed to the directory the
    /// prefix names (`tools/he` walks under `tools`). It runs on a request of
    /// its own, so every call sees the workspace as it is at that moment.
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

    /// `heph query //<package>:` on a request of its own, keeping only the
    /// targets that resolve.
    ///
    /// A provider's listing is a set of candidates: go lists `build` for every
    /// variant and `test` in every package, and `get` declines what `go list`
    /// rules out. Every site this feeds presents a name as a real target. So
    /// each candidate's spec is resolved ([`Engine::query_existing`]), and one
    /// that does not exist is dropped.
    ///
    /// A provider that cannot list the package, or a candidate whose `get`
    /// fails, is skipped, as in shell completion: the other targets are still
    /// worth offering. The skips are logged, since they are the only
    /// explanation for a short list.
    fn list_targets(&self, package: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .list_targets_meta(package)?
            .into_iter()
            .map(|t| t.name)
            .collect())
    }

    /// [`Self::list_targets`], each target with the meta of the spec the
    /// listing resolved. It is the same request, so the spec is not resolved
    /// again.
    fn list_targets_meta(&self, package: &str) -> anyhow::Result<Vec<ListedTarget>> {
        let m = Matcher::Package(PkgBuf::from(package));
        let gaps = Gaps::new(format!("//{package}"));
        let rs = self.engine.new_state();
        let walk = Arc::clone(&self.engine).query_existing(
            Arc::clone(&rs),
            &m,
            Discovery::KeepGoing(Arc::clone(&gaps)),
        );
        let listed = futures::executor::block_on(async {
            let addrs: Vec<Addr> = walk.try_collect().await?;
            let specs = futures::future::join_all(
                addrs
                    .iter()
                    .map(|addr| Arc::clone(&self.engine).get_spec(Arc::clone(&rs), addr)),
            )
            .await;
            anyhow::Ok(
                addrs
                    .into_iter()
                    .zip(specs)
                    .map(|(addr, spec)| ListedTarget {
                        // It resolved in the walk: a failure now only costs
                        // its doc.
                        meta: spec.ok().and_then(|s| s.meta.clone()),
                        name: addr.name.clone(),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .with_context(|| format!("listing the targets of //{package}"))?;
        if !gaps.is_empty() {
            tracing::warn!(
                package,
                gaps = ?gaps.report(),
                "lsp: listing skipped a provider or a target that failed to resolve"
            );
        }
        let mut listed = listed;
        listed.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        listed.dedup_by(|a, b| a.name == b.name);
        Ok(listed)
    }

    /// [`Engine::file_targets`] on a request of its own. A path the resolver
    /// refuses ([`FileTargetsRefused`], read typed from the chain) is the
    /// request's fault; anything else is the engine's.
    fn file_targets(&self, query: FileTargetsQuery) -> Result<FileTargetsAnswer, FileTargetsError> {
        let rs = self.engine.new_state();
        let found = futures::executor::block_on(Arc::clone(&self.engine).file_targets(
            rs,
            &query.file,
            query.text,
            query.line,
            query.explain,
        ));
        match found {
            Ok(found) => Ok(FileTargetsAnswer {
                json: file_targets_json(&found)
                    .context("rendering the attached targets")
                    .map_err(FileTargetsError::Failed)?,
                rows: found.rows,
            }),
            Err(e) => match e.downcast_ref::<FileTargetsRefused>() {
                Some(refused) => Err(FileTargetsError::Refused(refused.to_string())),
                None => Err(FileTargetsError::Failed(e)),
            },
        }
    }

    fn invalidate_changed(&self, rel: &str) {
        self.engine.invalidate_changed(rel);
    }

    fn invalidate_all_packages(&self) {
        self.engine.invalidate_all_packages();
    }

    fn local_plugin_paths(&self) -> Vec<std::path::PathBuf> {
        self.engine.local_plugin_paths()
    }
}

/// `heph inspect file --json` and `heph/fileTargets`: [`FileTargets`] through
/// [`FileView`], the one rendering, so the CLI and the editor return the same
/// document for the same bytes.
pub fn file_targets_json(found: &FileTargets) -> serde_json::Result<serde_json::Value> {
    serde_json::to_value(FileView::from(found))
}
