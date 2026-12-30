use crate::load;
use anyhow::Context as _;
use hengine::engine::plugin_host::{linked_parts, returned_kinds};
use plugin_runtime::load::{linked, linked_required};
use plugin_sdk::{Exported, Library};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::process::Command;
use tokio::runtime::Handle;

/// Whether the manifest that a release of the plugin `E` gets is true of it.
///
/// `tools/pluginmanifest` writes it without the plugin, from the `heph-plugin.json` in `crate_dir`
/// and the protocol's ledger. This runs that tool, and holds what it wrote to what `E` says that it
/// requires and to the kinds of component that it creates with `options`, which are for a plugin
/// that is not created without some.
///
/// Every plugin that heph releases has a test that calls this, and `tests/root/ci_gate.rs` fails for
/// one without. It needs `go`, which the devenv shell has.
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
    let parts = linked_parts("it", linked::<Library<E>>(&load, runtime)?)?;
    let kinds = returned_kinds(&parts).into_iter();
    let entries: Map<_, _> = kinds.map(|k| (k.key().to_owned(), "lib".into())).collect();
    let requires = linked_required::<Library<E>>()?.to_json();
    let is = json!({"entries": entries, "requires": requires});

    let written = written(Path::new(crate_dir), dir.path())?;
    let says = |at| written.pointer(at);
    let says = json!({"entries": says("/entries"), "requires": says("/host/requires")});
    anyhow::ensure!(
        says == is,
        "{crate_dir}/heph-plugin.json is not true of the plugin. The manifest of a release would \
         say\n  {says}\nand the plugin is\n  {is}"
    );
    Ok(())
}

/// The manifest that the tool writes for a library of the plugin in `crate_dir`.
fn written(crate_dir: &Path, dir: &Path) -> anyhow::Result<Value> {
    std::fs::write(dir.join("lib.so"), "").context("write a library")?;
    let out = dir.join("plugin.json");
    let mut tool = Command::new("go");
    tool.args(["run", ".", "-name", "it", "-local", "lib.so", "-crate"]);
    tool.arg(crate_dir).arg("-out").arg(&out);
    tool.current_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/pluginmanifest"
    ));
    hproc::descriptors::pass_only_stdio(&mut tool);
    let ran = tool.output().context("running go")?;
    let said = String::from_utf8_lossy(&ran.stderr);
    anyhow::ensure!(ran.status.success(), "tools/pluginmanifest: {said}");
    let manifest = std::fs::read(&out).context("read the manifest")?;
    serde_json::from_slice(&manifest).context("the manifest is no JSON")
}
