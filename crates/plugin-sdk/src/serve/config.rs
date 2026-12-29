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
    /// The plugin's `options:` in the workspace's configuration, to be read with
    /// [`decode_opt`](hplugin::config::decode_opt) and
    /// [`deny_unknown`](hplugin::config::deny_unknown). A user may have written a secret there.
    pub options: Options,
    pub workspace_root: PathBuf,
    /// A directory of the plugin's own. heph has made it and never cleans it. Every version of the
    /// plugin, and every heph process at work in the workspace, has the same one at the same time.
    pub state_dir: PathBuf,
    pub walk_ignore: WalkIgnore,
    /// Calls the functions of any plugin, for a component to keep: until heph has loaded every plugin
    /// a call fails, and so while this one is built.
    pub functions: Arc<dyn FunctionCaller>,
    /// The files that the plugin's manifest lists.
    pub assets: Assets,
    /// What this heph has of [`heph`](super::heph).
    pub heph: Has,
}

/// What of [`heph`](super::heph) is there, to be asked before it is used. It stays as it is for as
/// long as the plugin is loaded, so a component may keep a copy.
///
/// An answer may only choose another way to the same bytes. heph's cache has no part for what heph
/// itself has: what one heph stored, another one takes. So a plugin whose output would be another
/// without a feature needs the feature ([`PluginDef::needs`](super::PluginDef::needs)), or its driver
/// puts the answer into the hash of the target's definition.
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

    /// Also false if this heph has it, and cannot give it over the way that it reaches the plugin.
    pub fn has(&self, what: Need) -> bool {
        self.0.has(what.0)
    }
}

impl std::fmt::Debug for Has {
    /// The names of those that are there.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hephs = features::ALL.iter().filter(|it| it.side == Side::Heph);
        let there = hephs.filter(|it| self.0.has(it));
        f.debug_set().entries(there.map(|it| it.name)).finish()
    }
}

impl std::fmt::Debug for CreateCx {
    /// Without the options' values, which may be secret.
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
    /// All but the log filter, which is not the author's.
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
