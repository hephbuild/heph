use super::*;
use crate::engine::plugin_manifest::{ManifestOrigin, parse_manifest_bytes};
use serde_json::json;

const SUM: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// A plugin `p` with a file asset `tool` and an archive asset `src`.
fn files() -> PluginFiles {
    let m = json!({
        "manifest": 1, "name": "p", "version": "1.0.0",
        "host": {"name": "core.native", "requires": "0.25.0"},
        "entries": {"drivers": "tool"},
        "assets": {
            "tool": [{"url": "tool", "checksum": SUM}],
            "src": [{"url": "src.tar.zst", "encoding": "tar+zstd", "checksum": SUM}]
        }
    });
    let manifest = parse_manifest_bytes(
        m.to_string().as_bytes(),
        "https://h/p.json",
        ManifestOrigin::Url,
    )
    .expect("manifest");
    let files = PluginFiles::default();
    files.insert(
        "p".to_owned(),
        LoadedPlugin {
            manifest,
            base: crate::engine::plugin_manifest::ManifestBase::Url("https://h/p.json".to_owned()),
            platform: crate::engine::plugin_manifest::Platform::new("linux", "amd64"),
        },
    );
    files
}

fn refusal(files: &PluginFiles, path: &str) -> String {
    let err = files
        .resolve("p", path)
        .expect("p is loaded")
        .expect_err(path);
    format!("{err:#}")
}

/// Refused at the call, naming the path: outside the grammar, an unknown
/// asset, an archive asset without a relpath, a relpath on a file asset. A
/// file inside an archive is not checked before the asset is fetched.
#[test]
fn plugin_path_refusals() {
    let files = files();
    for (path, want) in [
        ("../x", "plugin p has no file \"../x\": "),
        ("a\\b", "plugin p has no file \"a\\\\b\": "),
        (
            "nope",
            "plugin p has no file \"nope\": it lists no asset nope",
        ),
        (
            "src",
            "plugin p has no file \"src\": src is an archive asset; name a file inside it, \
             src/<relpath>",
        ),
        (
            "tool/x",
            "plugin p has no file \"tool/x\": tool is a file asset; name it tool",
        ),
    ] {
        let got = refusal(&files, path);
        assert!(got.starts_with(want), "{path}: {got}");
    }
    for ok in ["tool", "src/scripts/build.sh", "src/missing/later"] {
        let resolved = files.resolve("p", ok).expect("loaded").expect(ok);
        assert_eq!(resolved.as_str(), ok);
    }
    assert!(files.resolve("other", "tool").is_none());
}

/// A plugin file target advertises 0 CPU, like `fs`: its run is a view (a
/// url asset is fetched before admission, a local one reads one file), so it
/// never queues behind a cpu request. Nothing can declare otherwise: the
/// target is synthetic.
#[tokio::test]
async fn plugin_file_target_advertises_view_cpu() {
    let driver = Driver::new(Arc::new(files()));
    let req = ParseRequest {
        request_id: "t".to_owned(),
        target_spec: Arc::new(TargetSpec {
            config: spec_config("p", "tool"),
            ..Default::default()
        }),
    };
    let def =
        hplugin::driver::Driver::parse(&driver, req, &hcore::hasync::StdCancellationToken::new())
            .await
            .expect("parse")
            .target_def;
    assert_eq!(
        def.resources.declared("cpu"),
        Some(hplugin::driver::Resources::VIEW_CPU)
    );
    assert_eq!(def.resources.len(), 1);
}

/// The synthetic target's config shape: the plugin name and the path, under
/// these keys, nothing else; its driver and its staged path.
#[test]
fn asset_target_config_golden() {
    assert_eq!(PLUGIN_FILES_PLUGIN, "plugin");
    assert_eq!(
        shown_config("node", "src/scripts/build.sh"),
        ["path=src/scripts/build.sh", "plugin=node"]
    );
    assert_eq!(
        out_path(
            "node",
            &PluginPath::parse("src/scripts/build.sh").expect("path")
        ),
        "__heph/plugin/node/src/scripts/build.sh"
    );
}

/// The stored hashout of a fixed `(plugin, asset, relpath, preimage)` is
/// frozen; the same bytes at two relpaths or in two plugins are two
/// hashouts (the out_path is in it).
#[test]
fn asset_hashout_pinned() {
    let variant = Variant {
        encoding: hplugin_store::Encoding::TarZstd,
        executable: false,
        checksum: hplugin_store::Checksum::parse(SUM).expect("checksum"),
    };
    let key = variant.key();
    let at = |plugin: &str, path: &str| {
        stored_hashout(
            &out_path(plugin, &PluginPath::parse(path).expect("path")),
            &key,
        )
    };
    assert_eq!(at("node", "src/scripts/build.sh"), "b2c4e407a26565b9");
    assert_ne!(
        at("node", "src/scripts/build.sh"),
        at("node", "src/scripts/other.sh")
    );
    assert_ne!(
        at("node", "src/scripts/build.sh"),
        at("deno", "src/scripts/build.sh")
    );
}
