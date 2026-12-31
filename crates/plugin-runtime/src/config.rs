//! What heph gives a plugin when it starts it.

use crate::assets::HostAssets;
use crate::host::HostedSource;
use crate::parts::PluginInit;
use anyhow::{Context as _, ensure};
use hplugin::config::Options;
use hplugin::function::{FunctionSlot, NAME_RULE, is_valid_name_segment};
use plugin_abi::agree::Switches;
use plugin_abi::convert::value::options_to_pb;
use plugin_abi::protocol::pb;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A plugin to load: everything except its library.
#[derive(Clone)]
pub struct Load {
    /// The name it is loaded under, `[a-z_][a-z0-9_]*`.
    pub name: String,
    /// Its version, and below it where its manifest is from. Both are for heph's messages, and the plugin
    /// does not get them. `None`: it was named by its path, without a manifest.
    pub version: Option<String>,
    pub manifest: Option<String>,
    /// Its `options:`, as written. A user may have written a secret there.
    pub options: Options,
    pub workspace_root: PathBuf,
    /// heph's home. The plugin gets the path of one directory in it, and not the path of the home.
    pub home: PathBuf,
    /// The directories that a walk of the workspace leaves out.
    pub skip_dirs: Vec<PathBuf>,
    /// The patterns of what else a walk leaves out, as the engine has them.
    pub skip_globs: Vec<String>,
    /// Every plugin's functions, for the plugin to call once all are loaded.
    pub functions: Arc<FunctionSlot>,
    /// The files that its manifest lists. `None`: it was named by its path, without a manifest.
    pub assets: Option<Arc<dyn HostAssets>>,
    /// The protocol features that heph turns off, so that the plugin sees an older heph. The default
    /// turns nothing off.
    pub switches: Switches,
}

/// Walks leave out every directory whose name starts with `.heph`, wherever it is in the workspace.
pub(crate) const SKIP_DIR_PREFIXES: &[&str] = &[".heph"];

impl std::fmt::Debug for Load {
    /// Without the options' values, which may be secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Load")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("manifest", &self.manifest)
            .field("options", &self.options.keys().collect::<Vec<_>>())
            .field("workspace_root", &self.workspace_root)
            .field("home", &self.home)
            .field("skip_dirs", &self.skip_dirs)
            .field("skip_globs", &self.skip_globs)
            .field("functions", &self.functions)
            .field("assets", &self.assets.is_some())
            .field("switches", &self.switches)
            .finish()
    }
}

impl Load {
    /// The plugin that `init` is for, without anything from a manifest.
    pub fn of(init: &PluginInit, options: Options, switches: Switches) -> Self {
        Self {
            switches,
            name: init.name.clone(),
            version: None,
            manifest: None,
            options,
            workspace_root: init.root.clone(),
            home: init.home.to_path_buf(),
            skip_dirs: init.skip_dirs.clone(),
            skip_globs: init.skip_globs.clone(),
            functions: Arc::clone(&init.functions),
            assets: None,
        }
    }

    /// The plugin that `init` is for, with what the manifest of `source` says of it.
    pub fn hosted(init: &PluginInit, source: &HostedSource, switches: Switches) -> Self {
        Self {
            version: Some(source.version.clone()),
            manifest: Some(source.manifest.clone()),
            assets: Some(Arc::clone(&source.assets)),
            ..Self::of(init, source.options.clone(), switches)
        }
    }

    /// Also creates the plugin's own directory on disk.
    pub(crate) fn to_pb(
        &self,
        log_filter: Option<pb::LogFilter>,
    ) -> anyhow::Result<pb::CreateConfig> {
        let Self {
            name,
            options,
            workspace_root,
            home,
            skip_dirs,
            skip_globs,
            version: _,
            manifest: _,
            // The plugin asks for each of them.
            functions: _,
            assets: _,
            // The switches take effect in heph's hello.
            switches: _,
        } = self;
        let state_dir = utf8(&state_dir(home, name)?, "the plugin's directory")?;
        let made = std::fs::create_dir_all(&state_dir);
        made.with_context(|| format!("making the plugin's directory {state_dir}"))?;
        let skip_dirs = skip_dirs.iter();
        let skip_dirs = skip_dirs.map(|dir| utf8(dir, "a directory left out of walks"));
        Ok(pb::CreateConfig {
            name: Some(name.clone()),
            options: options_to_pb(options, "options")?,
            workspace_root: Some(utf8(workspace_root, "the workspace")?),
            state_dir: Some(state_dir),
            skip_dirs: skip_dirs.collect::<anyhow::Result<_>>()?,
            skip_dir_prefixes: SKIP_DIR_PREFIXES.iter().map(|&p| p.to_owned()).collect(),
            log_filter: log_filter.into(),
            skip_globs: skip_globs.clone(),
            ..Default::default()
        })
    }
}

/// The directory of the plugin `name` in heph's `home`. The caller that gives it to the plugin must
/// create it.
pub(crate) fn state_dir(home: &Path, name: &str) -> anyhow::Result<PathBuf> {
    // The name becomes part of the path.
    ensure!(is_valid_name_segment(name), "its name is not {NAME_RULE}");
    Ok(home.join("plugin-state").join(name))
}

fn utf8(path: &Path, what: &str) -> anyhow::Result<String> {
    let text = path.to_str().map(ToOwned::to_owned);
    text.with_context(|| format!("a plugin cannot be told of {what}: {path:?} is not valid UTF-8"))
}
