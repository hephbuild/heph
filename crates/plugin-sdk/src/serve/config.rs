//! What a plugin is built from.

use super::Need;
use super::assets::Assets;
use anyhow::Context as _;
use hplugin::config::Options;
use hplugin::function::FunctionCaller;
use plugin_abi::convert::value::options_from_pb;
use plugin_abi::feature::{Features, Side};
use plugin_abi::protocol::{features, pb};
use std::path::PathBuf;
use std::sync::Arc;

pub use host_api::WalkIgnore;

/// What a plugin is built from.
#[derive(Clone)]
#[non_exhaustive]
pub struct CreateCx {
    /// The name the plugin was loaded under. Users reach its components by it.
    pub name: Arc<str>,
    /// The plugin's `options:` in the workspace's configuration. Read them with
    /// [`decode_opt`](hplugin::config::decode_opt) and
    /// [`deny_unknown`](hplugin::config::deny_unknown). They may hold a secret that a user wrote.
    pub options: Options,
    pub workspace_root: PathBuf,
    /// A directory that belongs to the plugin. heph creates it and never cleans it. All versions of
    /// the plugin, and all heph processes in the workspace, share it at the same time.
    pub state_dir: PathBuf,
    pub walk_ignore: WalkIgnore,
    /// Calls the functions of any plugin. A component keeps it for later: a call fails until heph
    /// has loaded every plugin, so it also fails while this plugin is built.
    pub functions: Arc<dyn FunctionCaller>,
    /// The files that the plugin's manifest lists.
    pub assets: Assets,
    /// Which features of [`heph`](super::heph) this heph has.
    pub heph: Has,
}

/// Says which features of [`heph`](super::heph) are there. Ask before you use one. The answers do
/// not change while the plugin is loaded, so a component may keep a copy.
///
/// Use an answer only to choose between two ways to the same bytes. heph's cache key does not hold
/// the features of heph, so one heph reuses what another one stored. If a plugin's output would be
/// different without a feature, the plugin must require the feature
/// ([`PluginDef::needs`](super::PluginDef::needs)). Otherwise its driver must put the answer into the
/// hash of the target's definition.
///
/// ```ignore
/// if cx.heph.has(heph::ARTIFACT_LOCAL_PATH) { /* name the file to a program */ }
/// // Otherwise it gets the same bytes on its standard input.
/// ```
#[derive(Clone)]
pub struct Has(Features);

impl Has {
    pub(super) fn new(features: Features) -> Self {
        Self(features)
    }

    /// Also false if this heph has the feature but cannot offer it over its link to the plugin.
    pub fn has(&self, what: Need) -> bool {
        self.0.has(what.0)
    }
}

impl std::fmt::Debug for Has {
    /// Prints the names of the features that are there.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hephs = features::ALL.iter().filter(|it| it.side == Side::Heph);
        let there = hephs.filter(|it| self.0.has(it));
        f.debug_set().entries(there.map(|it| it.name)).finish()
    }
}

impl std::fmt::Debug for CreateCx {
    /// Leaves out the values of the options, which may be secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateCx")
            .field("name", &self.name)
            .field("options", &self.options.keys().collect::<Vec<_>>())
            .field("workspace_root", &self.workspace_root)
            .field("state_dir", &self.state_dir)
            .field("walk_ignore", &self.walk_ignore)
            .field("heph", &self.heph)
            .finish_non_exhaustive()
    }
}

impl CreateCx {
    /// Takes everything but the log filter, which is not for the plugin's author.
    pub(super) fn from_pb(
        config: pb::CreateConfig,
        functions: Arc<dyn FunctionCaller>,
        assets: Assets,
        heph: Has,
    ) -> anyhow::Result<Self> {
        let path = |path: Option<String>, field| path.map(PathBuf::from).context(field);
        Ok(Self {
            name: config.name.context("CreateConfig.name")?.into(),
            options: options_from_pb(config.options, "CreateConfig.options")?,
            workspace_root: path(config.workspace_root, "CreateConfig.workspace_root")?,
            state_dir: path(config.state_dir, "CreateConfig.state_dir")?,
            walk_ignore: WalkIgnore::of(
                config.skip_dirs.into_iter().map(PathBuf::from).collect(),
                config.skip_dir_prefixes,
                config.skip_globs,
            ),
            functions,
            assets,
            heph,
        })
    }
}
