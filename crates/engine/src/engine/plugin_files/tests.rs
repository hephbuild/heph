//! Which path of a plugin is which target, what a target's config and hash are, and which paths are
//! refused.

use super::*;
use crate::engine::plugin_manifest::{ManifestOrigin, parse_manifest_bytes};
use serde_json::json;

const SUM: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// A plugin `p` with a file asset `tool` and an archive asset `src`.
fn files() -> PluginFiles {
    let m = json!({
        "manifest": 1, "name": "p", "version": "1.0.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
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
        std::sync::Arc::new(LoadedPlugin {
            manifest,
            base: crate::engine::plugin_manifest::ManifestBase::Url("https://h/p.json".to_owned()),
            platform: crate::engine::plugin_manifest::Platform::new("linux", "amd64"),
        }),
    );
    files
}

/// A `path:` manifest names its own file and every `local` variant,
/// resolved beside it, every platform's; a `url:` manifest (`p`) names
/// nothing.
#[test]
fn local_paths_are_path_manifests_and_their_local_assets() {
    let files = files();
    let m = json!({
        "manifest": 1, "name": "l", "version": "1.0.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {"drivers": "tool"},
        "assets": {
            "tool": [
                {"os": "linux", "arch": "amd64", "local": "bin/linux"},
                {"os": "darwin", "arch": "arm64", "local": "bin/darwin"}
            ],
            "src": [{"local": "src"}]
        }
    });
    let manifest = parse_manifest_bytes(
        m.to_string().as_bytes(),
        "/w/plugins/l/plugin.json",
        ManifestOrigin::Path,
    )
    .expect("manifest");
    files.insert(
        "l".to_owned(),
        std::sync::Arc::new(LoadedPlugin {
            manifest,
            base: crate::engine::plugin_manifest::ManifestBase::Path(
                "/w/plugins/l/plugin.json".into(),
            ),
            platform: crate::engine::plugin_manifest::Platform::new("linux", "amd64"),
        }),
    );
    let want: Vec<std::path::PathBuf> = [
        "/w/plugins/l/bin/darwin",
        "/w/plugins/l/bin/linux",
        "/w/plugins/l/plugin.json",
        "/w/plugins/l/src",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    assert_eq!(files.local_paths(), want);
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

/// A plugin file target advertises 0 CPU, like `fs`, so it never queues behind
/// a cpu request. Its run costs almost nothing: a url asset is fetched before
/// admission, and a local one reads one file. Nothing can declare otherwise,
/// because the target is synthetic.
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

/// A `local` tree holding `src/scripts/build.sh` (executable) and
/// `src/notes.txt`; its root, the `src` directory.
fn local_tree(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let root = dir.join("src");
    std::fs::create_dir_all(root.join("scripts")).expect("mkdir");
    let build = root.join("scripts/build.sh");
    std::fs::write(&build, "build\n").expect("write");
    std::fs::set_permissions(&build, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::write(root.join("notes.txt"), "n\n").expect("write");
    root
}

fn local(root: &std::path::Path, path: &str) -> anyhow::Result<(std::path::PathBuf, bool)> {
    local_file("p", &PluginPath::parse(path).expect("path"), root)
}

/// A path that matches a `local` tree's file only after case folding is
/// refused, in the leaf and in a parent, whether or not the filesystem is
/// case-insensitive: each segment is looked up in its directory's listing,
/// byte for byte.
#[test]
fn plugin_path_near_miss_in_local_tree() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = local_tree(dir.path());
    let (file, x) = local(&root, "src/scripts/build.sh").expect("exact");
    assert_eq!(file, root.join("scripts/build.sh"));
    assert!(x);
    assert!(!local(&root, "src/notes.txt").expect("notes").1);
    for near in [
        "src/scripts/Build.sh",
        "src/Scripts/build.sh",
        "src/NOTES.TXT",
    ] {
        let err = local(&root, near).expect_err(near);
        assert_eq!(format!("{err:#}"), missing_in_asset("p", near), "{near}");
    }
    for (path, why) in [
        ("src/scripts", "a directory"),
        ("src/nope", "missing"),
        ("src/scripts/build.sh/x", "under a file"),
    ] {
        let err = local(&root, path).expect_err(why);
        assert_eq!(format!("{err:#}"), missing_in_asset("p", path), "{why}");
    }
    let err = local(&root, "src").expect_err("a directory asset needs a relpath");
    assert!(
        format!("{err:#}").contains("src is an archive asset"),
        "{err:#}"
    );
    let err = local(&root.join("notes.txt"), "src/x").expect_err("a file asset");
    assert!(
        format!("{err:#}").contains("src is a file asset"),
        "{err:#}"
    );
    let unbuilt = root.join("unbuilt");
    let said = local(&unbuilt, "src/x").expect_err("nobody built the asset");
    let said = said.to_string();
    assert!(said.contains(&unbuilt.display().to_string()), "{said}");
    assert!(said.contains("so build it there"), "{said}");
}

/// A symlink on a `local` tree's path is refused, as is one beside it: the
/// listing of every directory on the path holds files and directories only.
#[test]
fn local_tree_symlink_refused() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = local_tree(dir.path());
    std::os::unix::fs::symlink("build.sh", root.join("scripts/link.sh")).expect("symlink");
    let err = local(&root, "src/scripts/build.sh").expect_err("a symlink beside it");
    let shown = format!("{err:#}");
    assert!(
        shown.starts_with(
            "plugin p file \"src/scripts/build.sh\": local asset directory src/scripts ("
        ),
        "{shown}"
    );
    assert!(shown.contains("is a symlink at link.sh"), "{shown}");
    assert!(local(&root, "src/notes.txt").is_ok(), "another directory");
}

/// A `local` asset's hashout is [`hwalk::fs_entry_hashout`] over its
/// out_path and the file's content hash, the exec bit included, like an
/// `@heph/fs:file`; its artifact is read in place.
#[test]
fn asset_hashout_pinned_local() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = local_tree(dir.path());
    let path = PluginPath::parse("src/scripts/build.sh").expect("path");
    let out = out_path("p", &path);
    let artifact = LocalFile {
        plugin: "p".to_owned(),
        path,
        root: root.clone(),
        out_path: out.clone(),
    }
    .artifact()
    .expect("artifact");
    let file = root.join("scripts/build.sh");
    let content = hwalk::file_hashout(&file, true).expect("hash");
    assert_eq!(artifact.hashout, hwalk::fs_entry_hashout(&out, &content));
    match artifact.content {
        outputartifact::Content::File(f) => {
            assert_eq!(f.source_path, file.to_str().expect("utf-8"));
            assert_eq!(f.out_path, out);
            assert!(f.x);
            assert!(f.passthrough);
        }
        _ => panic!("a local file is read in place"),
    }
}
