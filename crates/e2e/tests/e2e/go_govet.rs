//! `heph-govet` in the go plugin's own package: the asset `govet` as
//! `crates/plugin-go-cdylib/plugin.json` lists it, packed, and downloaded when a
//! target first runs it.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use heph::engine::config_yaml::{Options, PluginIdentifier, PluginSpec};
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::Platform;
use heph::engine::plugin_pack::{DirEncoding, PackOptions, pack};
use heph::engine::{Engine, OutputMatcher, PluginInit, PluginLoad, PluginParts, ResultOptions};
use hplugin_go::plugingo::{self, Provider};
use htestkit::{WorkspaceBuilder, artifact_string};
use plugin_testkit::{Load, Plugin};
use serde_json::{Value, json};

/// Says that it ran and what it was asked, then fails as the tool itself does.
const GOVET: &str = "#!/bin/sh\necho \"stand-in-govet $1\" >&2\nexit 3\n";
/// What `tools/heph-govet/package.sh` puts beside the binary.
const BESIDE: [&str; 3] = ["LICENSE", "THIRD_PARTY_NOTICES", "source.tar.gz"];

/// Runs plugin-go's own provider and drivers for the entries of the manifest,
/// without its library.
struct GoHost;

impl PluginHost for GoHost {
    fn check_requires(&self, _: &str, _: &Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[ComponentKind::Providers, ComponentKind::Drivers]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let load = Load {
            functions: Arc::clone(&init.functions),
            assets: Some(source.assets),
            ..plugin_testkit::load(&init.name, &init.root, &init.home)
        };
        let runtime = init.runtime.clone();
        // The testkit takes the current runtime, and a load has none.
        let _runtime = init.runtime.enter();
        plugin_testkit::parts_with(load, move |cx| {
            let provider = Provider::new(cx.workspace_root, runtime)?;
            let plugin = Plugin::new().provider(Arc::new(provider));
            Ok(plugingo::managed_drivers(None)
                .into_iter()
                .fold(plugin, |plugin, driver| plugin.driver(driver.into())))
        })
    }
}

/// Packs the go plugin's manifest from `dir`, as a release does, with a stand-in
/// for each file that it names. Only the host and the entries are the test's.
fn packed(dir: &Path) -> PluginSpec {
    use std::os::unix::fs::PermissionsExt;

    let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-go-cdylib/plugin.json");
    let real = std::fs::read_to_string(real).expect("the go plugin's manifest");
    let mut manifest: Value = serde_json::from_str(&real).expect("JSON");
    *manifest.pointer_mut("/host").expect("a host") = json!({"name": "test.go", "requires": 1});
    *manifest.pointer_mut("/entries").expect("entries") =
        json!({"providers": "lib", "drivers": "lib"});

    let locals = |asset: &str| -> Vec<std::path::PathBuf> {
        let variants = manifest.pointer(&format!("/assets/{asset}"));
        let variants = variants.and_then(Value::as_array).expect("variants");
        let local =
            |v: &Value| dir.join(v.pointer("/local").and_then(Value::as_str).expect("local"));
        variants.iter().map(local).collect()
    };
    for lib in locals("lib") {
        std::fs::write(lib, "lib").expect("a library");
    }
    for govet in locals("govet") {
        std::fs::create_dir(&govet).expect("mkdir");
        let bin = govet.join("heph-govet");
        std::fs::write(&bin, GOVET).expect("heph-govet");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        for file in BESIDE {
            std::fs::write(govet.join(file), format!("the {file}\n")).expect(file);
        }
    }

    let path = dir.join("plugin.json");
    std::fs::write(&path, manifest.to_string()).expect("the manifest");
    let packed = pack(
        &path,
        &PackOptions {
            out: dir.join("dist"),
            dir_encoding: DirEncoding::TarZstd,
            version: None,
            base_url: None,
        },
    )
    .expect("packs");
    PluginSpec {
        identifier: PluginIdentifier::Path(packed.manifest.display().to_string()),
        options: Options::new(),
        checksum: None,
        remote_cache_writes: false,
    }
}

async fn run(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let options = ResultOptions::default();
    let result = Arc::clone(e)
        .result_addr(e.new_state(), &addr, OutputMatcher::All, &options)
        .await?;
    Ok(artifact_string(&result))
}

/// Loading the plugin and resolving a target that runs `heph-govet` download
/// nothing. The first run does, once, and gets a program that runs, with its
/// license, its notices and its source in the same archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heph_govet_is_downloaded_with_its_license_on_first_use() -> anyhow::Result<()> {
    let plugin = hcore::fsutil::tempdir()?;
    let spec = packed(plugin.path());
    let store = plugin.path().join("store");
    let ws = WorkspaceBuilder::new()?
        .with_plugin("test", |_| {
            Ok(PluginParts {
                hosts: vec![HostDef {
                    local: "go".to_owned(),
                    host: Arc::new(GoHost),
                }],
                ..Default::default()
            })
        })
        .with_engine(move |e| {
            e.register_plugins_with(&[spec], &PluginLoad::new(&store, Platform::host()))
                .expect("the go plugin loads");
        })
        .build()?;
    ws.write_file("go.mod", "module example.com/m\n\ngo 1.24\n");
    ws.write_file(".golangci.yml", "version: \"2\"\n");
    ws.write_file("p/p.go", "package p\n");
    let e = &ws.engine;
    let fetches = || e.plugin_file_counters().fetches;

    let check = heph::htaddr::parse_addr("//p:format-check")?;
    Arc::clone(e).meta(e.new_state(), &check).await?;
    assert_eq!(fetches(), 0, "to load the plugin and key a target");

    let err = run(e, "//p:format-check").await.expect_err("exits 3");
    let log = e.failure_slots().slot_dir(&check).join("log.txt");
    let log = std::fs::read_to_string(log).with_context(|| format!("{err:#}"))?;
    assert!(log.contains("stand-in-govet -format"), "{log}");
    assert_eq!(fetches(), 1, "for the first run");

    for file in BESIDE {
        let addr = format!("//@heph/plugin/go:file@path=govet/{file}");
        assert_eq!(run(e, &addr).await?, format!("the {file}\n"));
    }
    assert_eq!(fetches(), 1, "all of it is one archive");
    Ok(())
}
