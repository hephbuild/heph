use crate::load;
use anyhow::{Context as _, ensure};
use hengine::engine::plugin_host::linked_parts;
use hengine::engine::plugin_manifest::{
    CORE_NATIVE, EntryKind, ManifestOrigin, Platform, VariantSource, parse_manifest_bytes,
};
use plugin_runtime::load::linked;
use plugin_sdk::{Exported, Library};
use std::collections::BTreeSet;
use std::path::Path;
use tokio::runtime::Handle;

/// Checks that the `plugin.json` in `crate_dir` describes the plugin `E`. `heph tool plugin pack` makes
/// the plugin's release from that file.
///
/// - The entries must be the kinds of component that `E` creates. `options` are for a plugin that needs
///   some to be created.
/// - The crate `plugin-<p>-cdylib` must be the plugin `<p>`, with a library for each platform that heph
///   supports.
///
/// This does not check what the library requires, because `pack` reads that from the library.
///
/// Every plugin that heph releases has a test that calls this. `tests/root/ci_gate.rs` fails for a
/// plugin without one.
pub fn release_manifest<E: Exported>(
    crate_dir: &str,
    options: &[(&str, &str)],
) -> anyhow::Result<()> {
    let runtime = Handle::try_current().context("a plugin is loaded in a tokio runtime")?;
    let dir = tempfile::tempdir().context("make a home")?;
    let mut load = load("it", dir.path(), dir.path());
    for (name, value) in options {
        load.options.insert((*name).into(), (*value).into());
    }
    let creates = linked_parts("it", linked::<Library<E>>(&load, runtime)?)?.kinds();
    let path = Path::new(crate_dir).join("plugin.json");
    let manifest = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    check(&manifest, &path, &creates)
}

fn check(manifest: &[u8], path: &Path, creates: &BTreeSet<EntryKind>) -> anyhow::Result<()> {
    let src = path.display().to_string();
    let manifest = parse_manifest_bytes(manifest, &src, ManifestOrigin::Pack)?;
    manifest.check_known_keys()?;

    let folder = path.parent().and_then(|dir| dir.file_name()?.to_str());
    let plugin = folder.and_then(|name| name.strip_prefix("plugin-")?.strip_suffix("-cdylib"));
    let plugin = plugin.with_context(|| format!("{src}: its folder is no plugin-<p>-cdylib"))?;
    let name = &manifest.name;
    ensure!(name == plugin, "{src}: its name is {name}, not {plugin}");

    let listed = |kinds: &BTreeSet<EntryKind>| {
        let keys: Vec<_> = kinds.iter().map(|kind| kind.key()).collect();
        keys.join(", ")
    };
    let entries = manifest.entries.iter();
    let native = entries.filter(|entry| entry.host.name == CORE_NATIVE);
    let native: BTreeSet<_> = native.map(|entry| entry.kind).collect();
    ensure!(
        native == *creates && manifest.entries.len() == native.len(),
        "{src}: its entries on {CORE_NATIVE} are {}, of {}, but the plugin creates {}",
        listed(&native),
        manifest.entries.len(),
        listed(creates)
    );

    // All native entries of a manifest name the same asset, so the first one is enough.
    let library = manifest.entries.first().context("no entry")?.path.asset();
    let library = manifest.assets.get(library).context("no library")?;
    let variants = library.variants();
    let variants: Vec<_> = variants.map(|v| (v.platform.clone(), &v.source)).collect();
    let wanted = [
        ("darwin", "arm64", "dylib"),
        ("linux", "amd64", "so"),
        ("linux", "arm64", "so"),
    ];
    let wanted = wanted.map(|(os, arch, ext)| {
        let path = format!("plugin-{plugin}_{os}_{arch}.{ext}");
        (Some(Platform::new(os, arch)), VariantSource::Local { path })
    });
    let wanted: Vec<_> = wanted.iter().map(|(p, s)| (p.clone(), s)).collect();
    ensure!(
        variants == wanted,
        "{src}: its libraries are {variants:?}, not {wanted:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check refuses a manifest that does not describe the plugin, even one that `pack` would
    /// publish.
    #[test]
    fn what_is_not_true_is_refused() {
        let good = include_str!("../../plugin-k8s-cdylib/plugin.json");
        let creates = BTreeSet::from([EntryKind::Functions, EntryKind::Presenters]);
        let path = Path::new("crates/plugin-k8s-cdylib/plugin.json");
        check(good.as_bytes(), path, &creates).expect("the plugin's own");

        for (from, to, why) in [
            (r#""name": "k8s""#, r#""name": "k9s""#, "its name is k9s"),
            (r#""functions": "lib","#, "", "are presenters, of 1,"),
            (r#""functions""#, r#""drivers""#, "are drivers, presenters,"),
            (r#""functions""#, r#""functoins""#, "functoins"),
            (r#""arch": "amd64""#, r#""arch": "riscv64""#, "libraries"),
            ("plugin-k8s_linux_amd64", "k8s", "its libraries are"),
        ] {
            let bad = good.replacen(from, to, 1);
            assert_ne!(bad, good, "{from}");
            let said = check(bad.as_bytes(), path, &creates).expect_err(to);
            assert!(said.to_string().contains(why), "{to}: {said}");
        }
        let elsewhere = check(good.as_bytes(), Path::new("k8s/plugin.json"), &creates);
        assert!(elsewhere.is_err());
    }
}
