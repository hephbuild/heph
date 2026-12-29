//! `heph tool plugin pack` of a plugin whose library is there: its manifest says what the library
//! requires. And of a release, whose manifest `tools/pluginmanifest` writes.

use super::*;
use hengine::engine::PluginLoad;
use hengine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use hengine::engine::plugin_manifest::{ManifestOrigin, Platform, parse_manifest_bytes};
use hengine::engine::plugin_pack::{DirEncoding, PackOptions, Packed, pack};
use plugin_abi::protocol::plugin_hello;
use serde_json::{Value as Json, json};

/// A plugin's directory, whose manifest has `lib` for this heph's own host.
struct Plugin {
    dir: hcore::fsutil::TempDir,
    library: PathBuf,
}

impl Plugin {
    fn of(library: &Path) -> Self {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let own = dir.path().join("lib.so");
        std::fs::copy(library, &own).expect("a library of its own");
        Self { dir, library: own }
    }

    fn in_c(source: &str) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        Self::of(&c_library(dir.path(), source))
    }

    /// Packs it, with `host` and `entries` in its manifest.
    fn packed_with(&self, manifest: Json) -> anyhow::Result<Packed> {
        let path = self.dir.path().join("plugin.json");
        std::fs::write(&path, manifest.to_string())?;
        let options = PackOptions {
            out: self.dir.path().join("dist"),
            dir_encoding: DirEncoding::TarZstd,
            base_url: None,
        };
        if options.out.exists() {
            std::fs::remove_dir_all(&options.out)?;
        }
        pack(&path, &options)
    }

    /// What the published manifest's host requires, if the development one says `requires`.
    fn packed(&self, requires: Option<Json>) -> anyhow::Result<Json> {
        let host = match requires {
            Some(requires) => json!({"name": "core.native", "requires": requires}),
            None => json!({"name": "core.native"}),
        };
        let packed = self.packed_with(json!({
            "manifest": 1, "name": "it", "version": "1.0.0", "host": host,
            "entries": {"drivers": "lib"}, "assets": {"lib": [{"local": "lib.so"}]},
        }))?;
        anyhow::ensure!(packed.warnings.is_empty(), "{:?}", packed.warnings);
        let manifest = published(&packed);
        let requires = manifest.pointer("/host/requires").cloned();
        requires.ok_or_else(|| anyhow::anyhow!("published without requires"))
    }

    fn refused(&self, requires: Option<Json>) -> String {
        let why = self.packed(requires).expect_err("refused");
        let why = format!("{why:#}");
        let manifest = self.dir.path().join("plugin.json");
        let who = format!("plugin \"it\" (manifest {}): ", manifest.display());
        assert!(!self.dir.path().join("dist").exists(), "nothing written");
        let why = why.strip_prefix(&who).expect(&why);
        why.replace(&self.library.display().to_string(), "LIBRARY")
    }
}

fn published(packed: &Packed) -> Json {
    let text = std::fs::read_to_string(&packed.manifest).expect("the manifest");
    serde_json::from_str(&text).expect("JSON")
}

/// `{"protocol": [min, max]}` of the fixture.
fn own() -> Json {
    let hello = plugin_hello("fixture", &[]).expect("a hello");
    json!({"protocol": [hello.min, hello.max]})
}

#[test]
fn the_manifest_says_what_the_library_does() {
    let plugin = Plugin::of(&library());
    assert_eq!(plugin.packed(None).expect("packs"), own());

    // Also what this heph has not.
    let packed = || plugin.packed(None);
    let needs = features::saying_in(&plugin.library, "!later.thing", packed);
    let mut more = own();
    more["needs"] = json!(["later.thing"]);
    assert_eq!(needs.expect("the fixture").expect("packs"), more);

    // Said already, in other words and with a key of a later heph.
    let mut said = own();
    said["needs"] = json!([]);
    said["later"] = json!(1);
    assert_eq!(plugin.packed(Some(said.clone())).expect("packs"), said);
}

/// Each entry that names the host itself gets it, and the other host keeps its own.
#[test]
fn an_entrys_own_host_says_it_too() {
    let plugin = Plugin::of(&library());
    std::fs::create_dir(plugin.dir.path().join("star")).expect("a directory");
    std::fs::write(plugin.dir.path().join("star/it.star"), "").expect("a module");
    let native = json!({"host": {"name": "core.native"}, "path": "lib"});
    let packed = plugin.packed_with(json!({
        "manifest": 1, "name": "it", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"drivers": native, "hooks": native, "functions": "star/it.star"},
        "assets": {"lib": [{"local": "lib.so"}], "star": [{"local": "star"}]},
    }));
    let manifest = published(&packed.expect("packs"));
    assert_eq!(manifest["host"]["requires"], json!(1));
    for kind in ["drivers", "hooks"] {
        assert_eq!(manifest["entries"][kind]["host"]["requires"], own());
    }
}

#[test]
fn a_manifest_that_says_otherwise_is_refused() {
    let plugin = Plugin::of(&library());
    let mut lower = own();
    lower["needs"] = json!(["runtime_read"]);
    for written in [lower, json!("0.28.0"), json!(1)] {
        assert_eq!(
            plugin.refused(Some(written.clone())),
            format!(
                "host.requires is {written}, but the library LIBRARY requires {}. Leave requires \
                 out: pack reads it from the library",
                own()
            )
        );
    }
}

/// No heph loads it, whatever is written.
#[test]
fn a_library_built_before_is_refused() {
    let plugin = Plugin::in_c("int heph_plugin_create(void) { return 0; }");
    for written in [None, Some(own()), Some(json!("0.28.0"))] {
        assert_eq!(
            plugin.refused(written),
            "the library LIBRARY was built before heph's plugin protocol. Rebuild it, then pack \
             again"
        );
    }
}

/// What no manifest helps: it is not published, whatever is written.
#[test]
fn what_is_no_plugin_is_refused() {
    let not_a_plugin = Plugin::in_c("int zlib_version(void) { return 1; }");
    let too_new = Plugin::in_c("int heph_plugin_connect_2(void) { return 1; }");
    let program = Plugin::of(&std::env::current_exe().expect("this test's path"));
    for (plugin, why) in [
        (not_a_plugin, "it is a shared library, but not one of a "),
        (too_new, "it needs a newer heph than this one. "),
        (program, "it is a program, not a shared library. "),
    ] {
        for written in [None, Some(own()), Some(json!("0.28.0"))] {
            let said = plugin.refused(written);
            let begins = format!("reading what the library requires: LIBRARY: {why}");
            assert!(said.starts_with(&begins), "{said}");
        }
    }
}

/// This machine may lack what the library is linked with, and another has it.
#[test]
fn a_library_that_the_system_cannot_load_is_not_checked() {
    let source = "int nowhere(void); int heph_plugin_create(void) { return nowhere(); }";
    let plugin = Plugin::in_c(source);
    let said = plugin.refused(None);
    let begins = "host core.native has no requires, and pack cannot read it from the library: \
                  LIBRARY: the system cannot load it. ";
    assert!(said.starts_with(begins), "{said}");
    let this = Platform::host();
    let ends = format!(". Pack on a {this} machine that can load it");
    assert!(said.ends_with(&ends), "{said}");

    let packed = plugin.packed_with(json!({
        "manifest": 1, "name": "it", "version": "1.0.0",
        "host": {"name": "core.native", "requires": own()},
        "entries": {"drivers": "lib"}, "assets": {"lib": [{"local": "lib.so"}]},
    }));
    let packed = packed.expect("packs");
    assert_eq!(published(&packed)["host"]["requires"], own());
    let [warning] = &packed.warnings[..] else {
        panic!("{:?}", packed.warnings);
    };
    assert!(warning.contains("not checked against the library: "));
}

/// A release, from the built library to a plugin that heph has loaded: the probe reads the library
/// under the name it is published with, the generator writes the manifest from what the probe says,
/// and heph loads the library with it. Only the program between the first two is not the real one.
/// Needs `go`, which the devenv shell has.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_probe_says_is_released_and_loaded() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = hcore::fsutil::tempdir().expect("a directory");
    let [dist, root, heph] = ["dist", "root", "heph"].map(|name| dir.path().join(name));
    for dir in [&dist, &root] {
        std::fs::create_dir(dir).expect("a directory");
    }
    let Platform { os, arch } = Platform::host();
    let suffix = std::env::consts::DLL_SUFFIX;
    let file = format!("heph-it-plugin_{os}_{arch}{suffix}");
    let released = dist.join(&file);
    std::fs::copy(library(), &released).expect("a library of its own");

    let mut engine = Engine::new(Config::for_tests(&root)).expect("an engine");
    let probe = engine.probe_native_library(&released, Default::default());
    let probe = serde_json::to_string(&probe.expect("a plugin")).expect("JSON");
    // Answers for this library alone.
    let answers =
        format!("#!/bin/sh\ntest \"$*\" = \"tool probe-native $LIBRARY\" && echo '{probe}'\n");
    std::fs::write(&heph, answers).expect("a program");
    let runs = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&heph, runs).expect("a program");

    let manifest = dist.join("heph-it-plugin.json");
    let mut generator = Command::new("go");
    generator.args(["run", ".", "-name", "it", "-version", "1.0.0"]);
    generator
        .args(["-prefix", "heph-it-plugin", "-heph"])
        .arg(&heph);
    generator.arg("-from-dir").arg(&dist);
    generator.arg("-out").arg(&manifest);
    generator.env("LIBRARY", &released);
    let of = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/pluginmanifest");
    let ran = generator.current_dir(of).output().expect("running go");
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}");

    let written = std::fs::read(&manifest).expect("the manifest");
    let read = parse_manifest_bytes(&written, "it.json", ManifestOrigin::Url);
    let read = read.expect("a manifest that heph reads");
    let warnings = read.check_publishable(None).expect("a release");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(read.host.expect("a host").requires, own());

    let load = PluginLoad::new(&dir.path().join("store"), Platform::host());
    let entry = PluginSpec {
        identifier: PluginIdentifier::Path(manifest.display().to_string()),
        options: Default::default(),
        checksum: None,
        remote_cache_writes: false,
    };
    let loaded = engine.register_plugins_with(&[entry], &load);
    loaded.expect("heph loads what is released");
    let plugins = engine.plugins();
    let it = plugins.iter().find(|plugin| plugin.name == "it");
    let it = it.expect("the plugin");
    assert_eq!(it.provider.as_deref(), Some("it.targets"));
    assert!(!it.functions.is_empty(), "{it:?}");
}
