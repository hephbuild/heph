//! `heph tool plugin pack` of a plugin whose library is built: the published manifest says what the
//! library requires.

use super::*;
use hengine::engine::PluginLoad;
use hengine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use hengine::engine::plugin_manifest::{
    ManifestOrigin, Platform, VariantSource, parse_manifest_bytes,
};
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
            version: None,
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

    // The manifest also lists a feature that this heph does not have.
    let packed = || plugin.packed(None);
    let needs = features::saying_in(&plugin.library, "!later.thing", packed);
    let mut more = own();
    more["needs"] = json!(["later.thing"]);
    assert_eq!(needs.expect("the fixture").expect("packs"), more);

    // The manifest already says the same in another form, with a key of a later heph. `pack` keeps it.
    let mut said = own();
    said["needs"] = json!([]);
    said["later"] = json!(1);
    assert_eq!(plugin.packed(Some(said.clone())).expect("packs"), said);
}

/// Each entry that names the native host itself gets the library's `requires`. The other host keeps its own.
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

/// No heph with the plugin protocol loads such a library, whatever `requires` the manifest has.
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

/// `pack` does not publish such a file, whatever `requires` the manifest has.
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

/// This machine may lack what the library is linked with, while another machine has it. So a manifest that
/// has `requires` is packed with a warning.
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

/// An engine with the plugin whose manifest is at `manifest`.
fn configured(root: &Path, manifest: &Path) -> (Engine, anyhow::Result<()>) {
    let mut engine = Engine::new(Config::for_tests(root)).expect("an engine");
    let load = PluginLoad::new(&root.join("store"), Platform::host());
    let entry = PluginSpec {
        identifier: PluginIdentifier::Path(manifest.display().to_string()),
        options: Default::default(),
        checksum: None,
        remote_cache_writes: false,
    };
    let loaded = engine.register_plugins_with(&[entry], &load);
    (engine, loaded)
}

/// A `path:` entry can name the same manifest that `pack` takes. heph then reads what the library
/// requires, as `pack` does, and lists it.
#[tokio::test(flavor = "multi_thread")]
async fn a_development_manifest_is_loaded_without_requires() {
    let plugin = Plugin::of(&library());
    let entries = json!({"providers": "lib", "functions": "lib"});
    let of = |host: Json, lib: Json| {
        json!({"manifest": 1, "name": "it", "version": "1.0.0", "host": host,
               "entries": entries, "assets": {"lib": [lib]}})
    };
    let load = |manifest: Json| {
        let path = plugin.dir.path().join("plugin.json");
        std::fs::write(&path, manifest.to_string()).expect("a manifest");
        configured(plugin.dir.path(), &path)
    };
    let refused = |manifest: Json| {
        let why = load(manifest).1.expect_err("refused");
        let why = format!("{why:#}");
        let why = why.replace(&plugin.library.display().to_string(), "LIBRARY");
        why.replace(&plugin.dir.path().display().to_string(), "DIR")
    };
    let native = json!({"name": "core.native"});
    let local = json!({"local": "lib.so"});

    let (engine, loaded) = load(of(native.clone(), local.clone()));
    loaded.expect("heph loads it");
    let listed = engine.manifest_plugin_info("it").expect("the plugin");
    assert_eq!(listed.hosts[0].requires, own());
    drop(engine);

    // heph checks a `requires` that the manifest has against the library.
    let other = json!({"name": "core.native", "requires": {"protocol": [1, 1], "needs": ["x"]}});
    let said = refused(of(other, local.clone()));
    assert!(said.contains("x"), "{said}");

    // heph can read `requires` only from a local library, not from one that it has yet to download.
    let checksum = format!("sha256:{}", "0".repeat(64));
    let url = json!({"url": "https://h.invalid/lib", "checksum": checksum});
    let said = refused(of(native.clone(), url));
    assert!(
        said.ends_with(
            "plugin \"it\" (manifest DIR/plugin.json): host core.native has no requires; heph \
             tool probe-native <library> prints the requires of a built library"
        ),
        "{said}"
    );

    // A library that cannot be read gets the usual error for that, not one about `requires`.
    std::fs::remove_file(&plugin.library).expect("the library goes");
    let said = refused(of(native.clone(), local.clone()));
    assert!(
        said.contains("local asset lib (LIBRARY) is missing"),
        "{said}"
    );
    let before = Plugin::in_c("int heph_plugin_create(void) { return 0; }");
    // It needs a path of its own: for a path that a process has already loaded, Linux returns the library
    // in memory.
    let old = plugin.dir.path().join("old.so");
    std::fs::copy(&before.library, old).expect("another library");
    let said = refused(of(native, json!({"local": "old.so"})));
    assert!(
        said.contains("was built before heph's plugin protocol."),
        "{said}"
    );
}

/// A whole release, from the built library to the loaded plugin. `pack` gets a crate's `plugin.json`, with a
/// library for each platform, and heph loads what `pack` publishes.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_crate_declares_is_released_and_loaded() {
    let plugin = Plugin::of(&library());
    let this = Platform::host();
    let platforms = [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];
    let variants = platforms.map(|(os, arch)| {
        // A stand-in for the library of another platform, which `pack` does not open.
        let file = format!("lib_{os}_{arch}");
        std::fs::write(plugin.dir.path().join(&file), &file).expect("a stand-in");
        let own = Platform::new(os, arch) == this;
        json!({"os": os, "arch": arch, "local": if own { "lib.so" } else { &file }})
    });
    let packed = plugin.packed_with(json!({
        "manifest": 1, "name": "it", "version": "1.0.0", "host": {"name": "core.native"},
        "entries": {"providers": "lib", "functions": "lib"}, "assets": {"lib": variants},
    }));
    let packed = packed.expect("packs");
    assert!(packed.warnings.is_empty(), "{:?}", packed.warnings);

    let written = std::fs::read(&packed.manifest).expect("the manifest");
    let read = parse_manifest_bytes(&written, "it.json", ManifestOrigin::Url);
    let read = read.expect("a manifest that heph reads");
    let urls = read.assets["lib"].variants().map(|v| match &v.source {
        VariantSource::Url { url, .. } => url.as_str(),
        VariantSource::Local { path } => panic!("{path} is local"),
    });
    let urls: Vec<_> = urls.collect();
    let released = platforms.map(|(os, arch)| format!("plugin-it-lib_{os}_{arch}.zst"));
    assert_eq!(urls, released);
    assert_eq!(read.host.expect("a host").requires, own());

    let root = hcore::fsutil::tempdir().expect("a directory");
    let (engine, loaded) = configured(root.path(), &packed.manifest);
    loaded.expect("heph loads what is released");
    let plugins = engine.plugins();
    let it = plugins.iter().find(|plugin| plugin.name == "it");
    let it = it.expect("the plugin");
    assert_eq!(it.provider.as_deref(), Some("it.targets"));
    assert!(!it.functions.is_empty(), "{it:?}");
}
