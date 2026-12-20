//! The `buildfile.starlark` host: runs a Starlark plugin's `functions` entry.
//! The parse, exports and calls are `pluginbuildfile::scripted`'s, which does
//! not depend on the engine; this adapter is the engine's side of the seam and
//! reads the plugin's held tree for it, under the tree rules (I13).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::PluginInit;
use crate::engine::PluginParts;
use crate::engine::plugin_host::{
    ComponentKind, HostDef, HostedSource, PluginAssets, PluginHost, TreeHold,
};
use crate::engine::plugin_manifest::PluginPath;
use crate::pluginbuildfile::scripted::{self, FileError, PluginFiles, ScriptedPlugin};

/// The host, as the builtin `buildfile` plugin registers it.
pub fn host_def() -> HostDef {
    HostDef {
        local: scripted::HOST_LOCAL.to_owned(),
        host: Arc::new(StarlarkHost),
    }
}

#[derive(Debug)]
pub struct StarlarkHost;

impl PluginHost for StarlarkHost {
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        scripted::check_requires(plugin, requires)
    }

    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Functions]
    }

    fn requires_summary(&self) -> String {
        scripted::requires_summary()
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let files = TreeFiles { tree: &source.tree };
        let mut functions = Vec::new();
        for entry in &source.entries {
            if entry.kind != ComponentKind::Functions {
                anyhow::bail!("buildfile.starlark runs functions only, not {}", entry.kind);
            }
            let plugin = Arc::new(ScriptedPlugin::parse(
                &init.name,
                &source.version,
                entry.path.as_str(),
                &files,
            )?);
            functions.extend(plugin.function_defs());
        }
        Ok(PluginParts::default().with_functions(functions))
    }
}

/// A plugin's held tree, read by plugin path. A stored asset answers from its
/// recorded file list, byte for byte; a `local` one is checked component by
/// component as it is reached. No message names a path on disk (I7).
struct TreeFiles<'a> {
    tree: &'a PluginAssets,
}

impl TreeFiles<'_> {
    /// The file on disk plugin path `path` names, under the tree rules.
    fn file(&self, path: &str) -> Result<PathBuf, FileError> {
        let parsed = PluginPath::parse(path).map_err(|e| FileError::Other(anyhow::anyhow!(e)))?;
        let hold = self
            .tree
            .get(parsed.asset())
            .ok_or_else(|| FileError::NotStartup {
                asset: parsed.asset().to_owned(),
            })?;
        match hold {
            TreeHold::Stored(_) => hold.path_of(parsed.relpath()).ok_or(FileError::Missing),
            TreeHold::Local(root) => local_file(root, parsed.relpath()),
        }
    }
}

impl PluginFiles for TreeFiles<'_> {
    fn read(&self, path: &str) -> Result<String, FileError> {
        std::fs::read_to_string(self.file(path)?)
            .map_err(|e| FileError::Other(anyhow::anyhow!("reading {path}: {e}")))
    }

    fn locate(&self, path: &str) -> Option<PathBuf> {
        self.file(path).ok()
    }
}

/// The file `relpath` of the `local` asset at `root` (`None`: the asset is
/// the file), held to what a stored asset would allow: a portable name, every
/// component spelled exactly as on disk (a case-insensitive filesystem answers
/// `Functions.star` for `functions.star`), no symlink, a regular file.
fn local_file(root: &Path, relpath: Option<&str>) -> Result<PathBuf, FileError> {
    let other = |m: String| FileError::Other(anyhow::anyhow!(m));
    let Some(rel) = relpath else {
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| other(format!("reading the local asset: {e}")))?;
        if !meta.is_file() {
            return Err(other("the local asset is not a regular file".to_owned()));
        }
        return Ok(root.to_path_buf());
    };
    hplugin_store::check_tree([(rel, hplugin_store::NodeKind::File)])
        .map_err(|v| other(format!("{rel}: {v}")))?;
    let mut at = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(name) = parts.next() {
        let listed = std::fs::read_dir(&at)
            .map_err(|e| other(format!("listing {rel}: {e}")))?
            .filter_map(Result::ok)
            .any(|entry| entry.file_name() == name);
        if !listed {
            return Err(FileError::Missing);
        }
        at.push(name);
        let meta =
            std::fs::symlink_metadata(&at).map_err(|e| other(format!("reading {rel}: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(other(format!(
                "{rel}: {name} is a symlink; a plugin tree holds none"
            )));
        }
        let last = parts.peek().is_none();
        if (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Err(FileError::Missing);
        }
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn local_tree(dir: &Path) -> PluginAssets {
        PluginAssets::new(BTreeMap::from([(
            "src".to_owned(),
            TreeHold::Local(dir.to_path_buf()),
        )]))
    }

    fn read(tree: &PluginAssets, path: &str) -> Result<String, String> {
        TreeFiles { tree }.read(path).map_err(|e| match e {
            FileError::NotStartup { asset } => format!("not startup: {asset}"),
            FileError::Missing => "missing".to_owned(),
            FileError::Other(e) => format!("{e:#}"),
        })
    }

    /// A `load()` into an asset that is not in the start-up tree is refused
    /// at instantiate, naming the asset; a near-miss case and a symlink in a
    /// `local` tree are refused on every filesystem.
    #[test]
    fn load_reaches_startup_assets_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        std::fs::write(dir.path().join("functions.star"), "def app():\n    pass\n").unwrap();
        std::fs::write(dir.path().join("lib/x.star"), "def _x():\n    pass\n").unwrap();
        let tree = local_tree(dir.path());

        assert_eq!(
            read(&tree, "src/lib/x.star").unwrap(),
            "def _x():\n    pass\n"
        );
        assert_eq!(read(&tree, "docs/x.star").unwrap_err(), "not startup: docs");
        assert_eq!(read(&tree, "src/Functions.star").unwrap_err(), "missing");
        assert_eq!(read(&tree, "src/LIB/x.star").unwrap_err(), "missing");
        assert_eq!(read(&tree, "src/lib").unwrap_err(), "missing");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("functions.star", dir.path().join("link.star")).unwrap();
            let err = read(&tree, "src/link.star").unwrap_err();
            assert!(err.contains("is a symlink"), "{err}");
        }

        // The editor alone learns where a module's file is.
        let parsed = ScriptedPlugin::parse(
            "node",
            "0.1.0",
            "src/functions.star",
            &TreeFiles { tree: &tree },
        )
        .unwrap();
        let file = dir.path().join("functions.star").canonicalize().unwrap();
        assert_eq!(parsed.definition("app"), Some((file.as_path(), 1)));

        let entry = "load(\"//docs/x.star\", \"_x\")\ndef app():\n    pass\n";
        std::fs::write(dir.path().join("functions.star"), entry).unwrap();
        let err = format!(
            "{:#}",
            ScriptedPlugin::parse(
                "node",
                "0.1.0",
                "src/functions.star",
                &TreeFiles { tree: &tree }
            )
            .unwrap_err()
        );
        assert!(err.contains("reaches asset \"docs\""), "{err}");
        assert!(!err.contains(&dir.path().display().to_string()), "{err}");
    }
}
