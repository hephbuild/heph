//! What packing a plugin keeps of its manifest, and what it refuses to publish.

use super::*;

const FUNCTIONS: &str = "def app(name):\n    pass\n";

/// A development plugin `p` in a fresh directory: `src/` holding
/// `functions.star`, and `plugin.json` naming `assets` (JSON text).
fn dev(assets: &str) -> (hcore::fsutil::TempDir, PathBuf) {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    std::fs::create_dir_all(root.join("src")).expect("mkdir");
    std::fs::write(root.join("src/functions.star"), FUNCTIONS).expect("write");
    std::fs::write(
        root.join("plugin.json"),
        format!(
            r#"{{"manifest": 1, "name": "p", "version": "1.0.0",
                "host": {{"name": "buildfile.starlark", "requires": 1}},
                "entries": {{"functions": "src/functions.star"}},
                "assets": {assets}}}"#
        ),
    )
    .expect("write manifest");
    (dir, root)
}

fn opts(root: &Path) -> PackOptions {
    PackOptions {
        out: root.join("dist"),
        dir_encoding: DirEncoding::TarZstd,
        base_url: None,
    }
}

/// A symlink, or two names one case-insensitive filesystem holds as one
/// file, in a `local` directory fails `pack`, and nothing is written.
#[test]
fn plugin_pack_refuses_tree_rules() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}]}"#);
    std::os::unix::fs::symlink("functions.star", root.join("src/link.star")).expect("symlink");
    let err = pack(&root.join("plugin.json"), &opts(&root))
        .expect_err("a symlink is refused")
        .to_string();
    assert!(
        err.contains("asset src (")
            && err.ends_with(
                "is a symlink at link.star; plugin trees hold regular files and directories only"
            ),
        "{err}"
    );
    assert!(!root.join("dist").exists(), "nothing written");

    let (_dir, root) = dev(r#"{"src": [{"local": "src"}]}"#);
    std::fs::write(root.join("src/a.star"), "").expect("write");
    if root.join("src/A.star").exists() {
        eprintln!("skipping: this disk cannot hold two names that are one file on a Mac");
        return;
    }
    std::fs::write(root.join("src/A.star"), "").expect("write");
    let err = pack(&root.join("plugin.json"), &opts(&root))
        .expect_err("a case collision is refused")
        .to_string();
    assert!(err.contains("asset src ("), "{err}");
    assert!(!root.join("dist").exists(), "nothing written");
}

/// A packed directory parses back with every file checksummed, `entries`
/// as written, and leaves the manifest and the output out of a `.` tree.
#[test]
fn pack_publishes_dot_without_manifest_or_output() {
    let (_dir, root) = dev(r#"{"src": [{"local": "."}]}"#);
    std::fs::write(
        root.join("plugin.json"),
        r#"{"manifest": 1, "name": "p", "version": "1.0.0",
            "host": {"name": "buildfile.starlark", "requires": 1},
            "entries": {"functions": "src/src/functions.star"},
            "assets": {"src": [{"local": "."}]}}"#,
    )
    .expect("write manifest");
    std::fs::create_dir_all(root.join("dist")).expect("mkdir");
    std::fs::write(root.join("dist/stale"), "x").expect("write");
    let packed = pack(&root.join("plugin.json"), &opts(&root)).expect("packs");
    assert_eq!(packed.manifest, root.join("dist/p-plugin.json"));
    let names: Vec<String> = packed
        .files
        .iter()
        .map(|f| {
            f.path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names,
        ["p-src.tar.zst", "p-plugin.json", "p-plugin.json.sha256"]
    );
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["entries"]["functions"], "src/src/functions.star");
    assert_eq!(doc["assets"]["src"][0]["url"], "p-src.tar.zst");
    assert_eq!(doc["assets"]["src"][0]["encoding"], "tar+zstd");
    assert_eq!(
        std::fs::read_to_string(root.join("dist/p-plugin.json.sha256")).expect("read"),
        format!("{}\n", sha256_bytes(text.as_bytes()))
    );

    let tar = zstd::decode_all(File::open(root.join("dist/p-src.tar.zst")).expect("open"))
        .expect("unzstd");
    let mut entries: Vec<String> = tar::Archive::new(tar.as_slice())
        .entries()
        .expect("entries")
        .map(|e| {
            e.expect("entry")
                .path()
                .expect("path")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort_unstable();
    assert_eq!(entries, ["src/functions.star"]);
}

/// A native plugin whose `entries` name every credential and cache kind
/// (`presenters`, `sources`, `cache_backends`) publishes them as written,
/// and the published manifest parses back with each kind on its host.
#[test]
fn pack_keeps_credential_and_cache_entries() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("libp.so"), b"not a library").expect("write lib");
    std::fs::write(
        root.join("plugin.json"),
        r#"{"manifest": 1, "name": "p", "version": "1.0.0",
            "host": {"name": "core.native", "requires": "0.28.0"},
            "entries": {"cache_backends": "lib", "presenters": "lib",
                        "sources": "lib", "drivers": "lib"},
            "assets": {"lib": [{"local": "libp.so"}]}}"#,
    )
    .expect("write manifest");
    let packed = pack(&root.join("plugin.json"), &opts(&root)).expect("packs");
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        doc["entries"],
        serde_json::json!({"cache_backends": "lib", "presenters": "lib",
                           "sources": "lib", "drivers": "lib"})
    );
    let parsed = manifest::parse_manifest_bytes(
        text.as_bytes(),
        &packed.manifest.display().to_string(),
        ManifestOrigin::Path,
    )
    .expect("the published manifest parses");
    let mut kinds: Vec<(&str, &str)> = parsed
        .entries
        .iter()
        .map(|e| (e.kind.key(), e.host.name.as_str()))
        .collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        [
            ("cache_backends", "core.native"),
            ("drivers", "core.native"),
            ("presenters", "core.native"),
            ("sources", "core.native"),
        ]
    );
}

/// A loader skips a kind it does not know; `pack` refuses it, so a misspelled
/// one is not published. Nothing is written.
#[test]
fn pack_refuses_unknown_entry_kind() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}]}"#);
    let path = root.join("plugin.json");
    let mut doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
    doc["entries"]["function"] = doc["entries"]["functions"].clone();
    std::fs::write(&path, doc.to_string()).expect("write manifest");
    let opts = opts(&root);
    let err = pack(&path, &opts).expect_err("unknown kind").to_string();
    assert!(
        err.ends_with(
            "entries key \"function\" is not known to this heph; use one of providers, drivers, \
             functions, hooks, runners, presenters, sources, cache_backends, or a heph that knows \
             it"
        ),
        "{err}"
    );
    assert!(!opts.out.exists(), "nothing written");
}

/// An asset at an absolute `https` url is published as written, `executable`
/// included, beside the packed `local` ones; also when only some of its
/// platforms are at a url.
#[test]
fn pack_keeps_absolute_urls() {
    let sum = format!("sha256:{}", "a".repeat(64));
    let at_url = format!(
        r#"{{"url": "https://h/rel/tool", "checksum": "{sum}", "executable": true,
             "os": "linux", "arch": "amd64"}}"#
    );
    let (_dir, root) = dev(&format!(
        r#"{{"src": [{{"local": "src"}}], "tool": [{at_url}],
             "both": [{at_url}, {{"local": "b", "os": "darwin", "arch": "arm64"}}]}}"#
    ));
    std::fs::write(root.join("b"), "b").expect("write");
    let packed = pack(&root.join("plugin.json"), &opts(&root)).expect("packs");
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    let at_url: Value = serde_json::from_str(&at_url).expect("json");
    assert_eq!(doc["assets"]["src"][0]["url"], "p-src.tar.zst");
    assert_eq!(doc["assets"]["tool"], serde_json::json!([at_url]));
    assert_eq!(doc["assets"]["both"][0]["url"], "p-both_darwin_arm64.zst");
    assert_eq!(doc["assets"]["both"][1], at_url);
    // Nothing is written for a url.
    assert_eq!(packed.files.len(), 4, "{:?}", packed.files);
}

/// What `pack` cannot publish as written is refused, and the message says what
/// to do instead. Nothing is written.
#[test]
fn pack_refuses_urls_it_cannot_publish() {
    let sum = format!("sha256:{}", "a".repeat(64));
    let not_https = "asset tool has a url that is not an absolute https one; pack publishes a url \
                     as written. Write the file's https url, or name a file beside the manifest \
                     with local";
    for (assets, want) in [
        (
            format!(
                r#""src": [{{"local": "src"}}], "tool": [{{"url": "t", "checksum": "{sum}"}}]"#
            ),
            "asset tool has a relative url, but the manifest has local assets; name a file beside \
             the manifest with local, or write an absolute url",
        ),
        (
            format!(
                r#""src": [{{"url": "https://h/s.tar", "encoding": "tar", "checksum": "{sum}"}}],
                   "tool": [{{"url": "t", "checksum": "{sum}"}}]"#
            ),
            not_https,
        ),
        (
            format!(
                r#""src": [{{"local": "src"}}],
                   "tool": [{{"url": "http://h/t", "checksum": "{sum}"}}]"#
            ),
            not_https,
        ),
        (
            r#""src": [{"local": "src"}], "tool": [{"url": "https://h/t"}]"#.to_owned(),
            "a url needs a checksum, sha256:<64 lowercase hex> of its bytes",
        ),
        (
            format!(
                r#""src": [{{"local": "src"}}],
                   "tool": [{{"local": "src", "os": "linux", "arch": "arm64"}},
                            {{"url": "https://h/t", "checksum": "{sum}",
                              "os": "linux", "arch": "amd64"}}]"#
            ),
            "asset tool mixes a file and a directory across its variants",
        ),
    ] {
        let (_dir, root) = dev(&format!("{{{assets}}}"));
        let err = pack(&root.join("plugin.json"), &opts(&root)).expect_err("refused");
        let err = format!("{err:#}");
        assert!(err.contains(want), "{err}");
        assert!(!root.join("dist").exists(), "nothing written");
    }
}

/// Two outputs with one file name are refused, naming both assets.
#[test]
fn pack_refuses_output_collision() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}],
            "b": [{"local": "b", "os": "linux", "arch": "amd64"}],
            "b_linux_amd64": [{"local": "b"}]}"#);
    std::fs::write(root.join("b"), "b").expect("write");
    let err = pack(&root.join("plugin.json"), &opts(&root))
        .expect_err("collision")
        .to_string();
    assert_eq!(
        err,
        "pack: assets b and b_linux_amd64 both write p-b_linux_amd64.zst; rename one"
    );
}
