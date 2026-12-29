//! `buildfile.starlark` as a plugin host: what heph's engine asks of it,
//! answered by [`scripted`](super), and a plugin's held tree as the files
//! `scripted` reads.

use std::path::PathBuf;
use std::sync::Arc;

use hplugin_runtime::host::{HostedSource, PluginAssets, PluginHost, Revision};
use hplugin_runtime::parts::{ComponentKind, PluginInit, PluginParts};

use super::{FileError, PluginFiles, ScriptedPlugin};

/// Runs a Starlark plugin's `functions` entry.
#[derive(Debug)]
pub(crate) struct StarlarkHost;

impl PluginHost for StarlarkHost {
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        super::check_requires(plugin, requires)
    }

    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Functions]
    }

    fn requires_summary(&self) -> String {
        super::requires_summary()
    }

    /// It runs functions alone, and what one answers is in the target by value.
    fn revision(&self) -> Revision {
        Revision::NeverMatters
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let mut functions = Vec::new();
        for entry in &source.entries {
            if entry.kind != ComponentKind::Functions {
                anyhow::bail!("buildfile.starlark runs functions only, not {}", entry.kind);
            }
            let plugin = Arc::new(ScriptedPlugin::parse(
                &init.name,
                &source.version,
                entry.path.as_str(),
                source.tree.as_ref(),
            )?);
            functions.extend(plugin.function_defs());
        }
        Ok(PluginParts::default().with_functions(functions))
    }
}

impl PluginFiles for PluginAssets {
    fn read(&self, path: &str) -> Result<String, FileError> {
        std::fs::read_to_string(self.file(path)?)
            .map_err(|e| FileError::Other(anyhow::anyhow!("reading {path}: {e}")))
    }

    fn locate(&self, path: &str) -> Option<PathBuf> {
        self.file(path).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin_runtime::host::TreeHold;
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
        let parsed = ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &tree).unwrap();
        let file = dir.path().join("functions.star").canonicalize().unwrap();
        assert_eq!(parsed.definition("app"), Some((file.as_path(), 1)));

        let entry = "load(\"//docs/x.star\", \"_x\")\ndef app():\n    pass\n";
        std::fs::write(dir.path().join("functions.star"), entry).unwrap();
        let err = format!(
            "{:#}",
            ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &tree).unwrap_err()
        );
        assert!(err.contains("reaches asset \"docs\""), "{err}");
        assert!(!err.contains(&dir.path().display().to_string()), "{err}");
    }
}
