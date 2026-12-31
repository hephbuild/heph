//! `buildfile.starlark` as a host of plugins. It implements [`Adapter`], as the
//! host of any other author does. [`scripted`](super) does the work, and reads
//! the files of the guest.

use std::path::PathBuf;
use std::sync::Arc;

use host_api::{
    Adapter, AdapterInfo, ComponentKind, Components, Guest, GuestFiles, NoSuchFile, RequiresError,
};

use super::{FileError, HOST_LOCAL, PluginFiles, ScriptedPlugin};

/// Runs a Starlark plugin's `functions` entry.
#[derive(Debug)]
pub(crate) struct StarlarkHost;

impl Adapter for StarlarkHost {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new(
            HOST_LOCAL,
            &[ComponentKind::Functions],
            super::requires_summary(),
        )
    }

    fn check_requires(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
    ) -> Result<(), RequiresError> {
        super::check_requires(plugin, requires)
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let entry = guest.entry(ComponentKind::Functions)?;
        let plugin = ScriptedPlugin::parse(guest.name(), guest.version(), entry, &guest.files)?;
        let mut made = Components::default();
        made.functions.extend(Arc::new(plugin).function_defs());
        Ok(made)
    }
}

impl PluginFiles for GuestFiles {
    fn read(&self, path: &str) -> Result<String, FileError> {
        self.read_text(path)
            .map_err(|why| match why.downcast_ref() {
                Some(NoSuchFile::Asset { asset, .. }) => FileError::NotStartup {
                    asset: asset.clone(),
                },
                Some(NoSuchFile::File { .. }) => FileError::Missing,
                None => FileError::Other(why),
            })
    }

    fn locate(&self, path: &str) -> Option<PathBuf> {
        let (asset, file) = match path.split_once('/') {
            Some((asset, file)) => (asset, Some(file)),
            None => (path, None),
        };
        let root = self.assets().find(|it| it.name() == asset)?.root();
        Some(file.map_or_else(|| root.to_path_buf(), |file| root.join(file)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::plugin_path::PluginPath;
    use hplugin_runtime::adapter::guest_files;
    use hplugin_runtime::host::{HostedEntry, PluginAssets, TreeHold};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// The guest `node` whose `local` asset `src` is `dir`, as heph makes it
    /// each time that it starts one. An entry on another host names `docs`,
    /// the same directory.
    fn files(dir: &Path) -> GuestFiles {
        let asset = |name: &str| (name.to_owned(), TreeHold::Local(dir.to_path_buf()));
        let tree = PluginAssets::new(BTreeMap::from(["src", "docs"].map(asset)));
        let entry = HostedEntry {
            kind: ComponentKind::Functions,
            path: PluginPath::parse("src/functions.star").unwrap(),
        };
        let requires = serde_json::json!(1);
        guest_files("node", "0.1.0", requires, &[entry], &Arc::new(tree)).unwrap()
    }

    /// A `load()` into an asset that no entry on this host names is refused
    /// at instantiate, naming the asset.
    #[test]
    fn load_reaches_the_assets_of_its_own_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.star"), "_x = 1\n").unwrap();
        std::fs::write(dir.path().join("functions.star"), "def app():\n    pass\n").unwrap();
        let tree = || files(dir.path());

        // The editor alone learns where a module's file is.
        let parsed = ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &tree()).unwrap();
        let file = dir.path().join("functions.star").canonicalize().unwrap();
        assert_eq!(parsed.definition("app"), Some((file.as_path(), 1)));

        let entry = "load(\"//docs/x.star\", \"_x\")\ndef app():\n    pass\n";
        std::fs::write(dir.path().join("functions.star"), entry).unwrap();
        let err = format!(
            "{:#}",
            ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &tree()).unwrap_err()
        );
        assert!(err.contains("reaches asset \"docs\""), "{err}");
        assert!(!err.contains(&dir.path().display().to_string()), "{err}");
    }

    /// A bad file in the author's directory is no error while no script loads it. When a script
    /// loads a file that breaks the rules or cannot be read, the error names the file without its
    /// path on disk.
    #[test]
    fn only_what_is_loaded_is_checked() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| std::fs::write(dir.path().join(file), text).unwrap();
        symlink("/", dir.path().join("link.star")).unwrap();
        write("a\\b", "not portable");
        std::fs::write(dir.path().join("latin.star"), b"\xff").unwrap();
        let parse = |entry: &str| {
            write("functions.star", entry);
            let files = files(dir.path());
            let parsed = ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &files);
            parsed.map(drop).map_err(|why| format!("{why:#}"))
        };
        parse("def app():\n    pass\n").unwrap();
        for (file, said) in [
            ("link.star", "link.star is a symlink"),
            ("latin.star", "is not UTF-8"),
            ("x.star", "plugin \"node\" has no file src/x.star"),
        ] {
            let why = parse(&format!("load(\"./{file}\", _x = \"x\")\n")).unwrap_err();
            assert!(why.contains(said), "{why}");
            assert!(why.contains(&format!("load(\"./{file}\")")), "{why}");
            assert!(!why.contains(&dir.path().display().to_string()), "{why}");
        }
    }
}
