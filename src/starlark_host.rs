//! The `buildfile.starlark` host: runs a Starlark plugin's `functions` entry.
//! The parse, exports and calls are `pluginbuildfile::scripted`'s, which does
//! not depend on the engine; this adapter is the engine's side of the seam and
//! reads the plugin's held tree for it.

use std::path::PathBuf;
use std::sync::Arc;

use crate::engine::PluginInit;
use crate::engine::PluginParts;
use crate::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginAssets, PluginHost};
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

/// A plugin's held tree, read by plugin path.
struct TreeFiles<'a> {
    tree: &'a PluginAssets,
}

impl PluginFiles for TreeFiles<'_> {
    fn read(&self, path: &str) -> Result<String, FileError> {
        std::fs::read_to_string(self.tree.file(path)?)
            .map_err(|e| FileError::Other(anyhow::anyhow!("reading {path}: {e}")))
    }

    fn locate(&self, path: &str) -> Option<PathBuf> {
        self.tree.file(path).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::plugin_host::TreeHold;
    use std::collections::BTreeMap;

    /// A `load()` into an asset that is not in the start-up tree is refused
    /// at instantiate, naming the asset.
    #[test]
    fn load_reaches_startup_assets_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("functions.star"), "def app():\n    pass\n").unwrap();
        let tree = PluginAssets::new(BTreeMap::from([(
            "src".to_owned(),
            TreeHold::Local(dir.path().to_path_buf()),
        )]));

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
