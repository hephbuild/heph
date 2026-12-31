//! Runs a plugin on a host under test, without the engine.

use crate::{Load, Loaded};
use anyhow::Context as _;
use hmodel::plugin_path::PluginPath;
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use plugin_sdk::BoxFuture;
use plugin_sdk::host::ComponentKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::runtime::Handle;

/// Loads the plugin that `load` describes on `host`, which is one of [`Loaded::hosts`] of the plugin
/// under test. As in a real load, heph first asks the host whether it can run the plugin.
///
/// `requires` and `entries` are what the plugin's manifest would say. Each file or directory directly in
/// `dir` is an asset of the plugin with that name, so the path of an entry is relative to `dir`. The
/// files are read as `local` assets are: a file that is edited after the load fails to read.
pub fn guest(
    host: &RemoteHost,
    load: Load,
    requires: &serde_json::Value,
    entries: &[(ComponentKind, &str)],
    dir: &Path,
) -> anyhow::Result<Loaded> {
    let runtime = Handle::try_current().context("a plugin is loaded in a tokio runtime")?;
    host.check_requires(&load.name, requires)?;
    let entries = entries.iter().map(|&(kind, path)| {
        let path = PluginPath::parse(path);
        let path = path.map_err(|why| anyhow::anyhow!("the entry `{kind}`: {why}"))?;
        Ok(HostedEntry { kind, path })
    });
    let entries = entries.collect::<anyhow::Result<Vec<_>>>()?;
    let assets = Some(Arc::new(Files(dir.to_owned())) as _);
    let load = Load { assets, ..load };
    host.guest(&load, requires, &entries, runtime)
}

struct Files(PathBuf);

impl HostAssets for Files {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let tree = tree(self.0.join(name), name);
        let tree = tree.with_context(|| format!("the asset {name:?}"));
        Box::pin(async move { tree })
    }
}

fn tree(root: PathBuf, name: &str) -> anyhow::Result<HostAssetTree> {
    let is_file = root.metadata().context("looking for it")?.is_file();
    let mut files = Vec::new();
    match is_file {
        true => files.push(file(&root, name.to_owned())?),
        false => walk(&root, "", &mut files)?,
    }
    files.sort_unstable_by(|a, b| a.relpath.cmp(&b.relpath));
    Ok(HostAssetTree {
        root,
        is_file,
        files,
    })
}

fn walk(dir: &Path, below: &str, files: &mut Vec<HostAssetFile>) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("listing {dir:?}"))?;
    for entry in entries {
        let path = entry.with_context(|| format!("listing {dir:?}"))?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.with_context(|| format!("the name of {path:?} is not UTF-8"))?;
        match path.is_dir() {
            true => walk(&path, &format!("{below}{name}/"), files)?,
            false => files.push(file(&path, format!("{below}{name}"))?),
        }
    }
    Ok(())
}

fn file(path: &Path, relpath: String) -> anyhow::Result<HostAssetFile> {
    let facts = path
        .metadata()
        .with_context(|| format!("looking at {path:?}"))?;
    Ok(HostAssetFile {
        relpath,
        sha256: String::new(),
        executable: facts.permissions().mode() & 0o111 != 0,
    })
}
