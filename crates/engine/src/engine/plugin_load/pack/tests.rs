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
        version: None,
        base_url: None,
    }
}

/// `--version` is what a release is published as; the development manifest
/// stays as it is.
#[test]
fn pack_publishes_the_version_it_is_given() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}]}"#);
    let manifest = root.join("plugin.json");
    let before = std::fs::read(&manifest).expect("read");
    let version = Some("2.3.4".to_owned());
    let options = PackOptions {
        version,
        ..opts(&root)
    };
    let packed = pack(&manifest, &options).expect("packs");
    assert_eq!(packed.version, "2.3.4");
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["version"], "2.3.4");
    assert_eq!(std::fs::read(&manifest).expect("read"), before);
}

/// A folder's manifest is `plugin.json`, or one named as `pack` names it.
#[test]
fn a_folder_is_searched_for_its_one_manifest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let write = |name: &str| std::fs::write(dir.path().join(name), "{}").expect("write");
    for other in ["x-plugin.json", "plugin-x.json.sha256", "plugins.json"] {
        write(other);
    }
    let err = find_manifest(dir.path()).expect_err("none is a manifest");
    assert!(err.to_string().contains("plugin-<name>.json"), "{err}");
    write("plugin-x.json");
    let found = find_manifest(dir.path()).expect("the one");
    assert_eq!(found, dir.path().join("plugin-x.json"));
    write("plugin.json");
    let err = find_manifest(dir.path()).expect_err("two");
    assert!(
        err.to_string().contains("(plugin-x.json, plugin.json)"),
        "{err}"
    );
}

/// A release with one platform missing would be a plugin that this platform
/// cannot load.
#[test]
fn pack_names_the_platform_whose_file_is_missing() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}], "tool": [
        {"os": "linux", "arch": "amd64", "local": "tool_amd64"},
        {"os": "linux", "arch": "arm64", "local": "tool_arm64"}]}"#);
    std::fs::write(root.join("tool_amd64"), "tool").expect("write");
    let err = pack(&root.join("plugin.json"), &opts(&root)).expect_err("a file is missing");
    let err = format!("{err:#}");
    let missing = root.join("tool_arm64");
    let at = format!("local asset tool for linux/arm64 ({}): ", missing.display());
    assert!(
        err.starts_with("plugin \"p\" (manifest ") && err.contains(&at),
        "{err}"
    );
    assert!(!root.join("dist").exists(), "nothing written");
}

/// The window covers a whole file, which the level alone does not ensure, and
/// heph's decoder accepts the largest window.
#[test]
fn heph_decodes_the_window_that_pack_compresses_with() {
    // The block has no repeats inside it. The file repeats the whole block 10 MiB
    // later, which is too far for the window of the level.
    let mut state = 1u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    };
    let block: Vec<u8> = std::iter::repeat_with(&mut random)
        .take(1 << 16)
        .flatten()
        .collect();
    let mut tool = block.clone();
    tool.resize(10 << 20, 0);
    tool.extend_from_slice(&block);

    let (_dir, root) = dev(r#"{"src": [{"local": "src"}], "tool": [{"local": "tool"}]}"#);
    std::fs::write(root.join("tool"), &tool).expect("write");
    pack(&root.join("plugin.json"), &opts(&root)).expect("packs");
    let packed = std::fs::read(root.join("dist/plugin-p-tool.zst")).expect("read");
    assert!(
        packed.len() < block.len() * 3 / 2,
        "the second block is not matched: {}",
        packed.len()
    );
    // Decodes as the plugin store does.
    let decoded = |packed: &[u8]| {
        let [from, to] = ["packed", "decoded"].map(|name| root.join(name));
        std::fs::write(&from, packed).expect("write");
        let opts = archive::decode::DecodeOptions {
            limits: archive::Limits {
                max_bytes: MAX_ASSET_BYTES,
                max_entries: 1,
            },
            executable: false,
        };
        archive::decode(&from, archive::Encoding::Zstd, &to, opts, &|| false)
            .expect("heph decodes it");
        let bytes = std::fs::read(&to).expect("read");
        std::fs::remove_file(&to).expect("remove");
        bytes
    };
    assert!(decoded(&packed) == tool, "the same bytes");

    let largest = compression(MAX_ASSET_BYTES);
    assert_eq!(largest.long_window, Some(27));
    let mut encoder = largest.encoder(Vec::new()).expect("a stream");
    encoder.write_all(b"small").expect("write");
    // Without this, the end of the input is known and shrinks the window.
    encoder.flush().expect("flush");
    assert_eq!(decoded(&encoder.finish().expect("finish")), b"small");
}

/// `pack` fails on a `local` directory with a symlink, or with two names that
/// are one file on a case-insensitive filesystem. Nothing is written.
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

/// The manifest of a packed directory parses back with every file checksummed
/// and `entries` as written. A `.` tree has neither the manifest nor the output.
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
    assert_eq!(packed.manifest, root.join("dist/plugin-p.json"));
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
        [
            "plugin-p-src.tar.zst",
            "plugin-p.json",
            "plugin-p.json.sha256"
        ]
    );
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["entries"]["functions"], "src/src/functions.star");
    assert_eq!(doc["assets"]["src"][0]["url"], "plugin-p-src.tar.zst");
    assert_eq!(doc["assets"]["src"][0]["encoding"], "tar+zstd");
    assert_eq!(
        std::fs::read_to_string(root.join("dist/plugin-p.json.sha256")).expect("read"),
        format!("{}\n", sha256_bytes(text.as_bytes()))
    );

    let tar = zstd::decode_all(File::open(root.join("dist/plugin-p-src.tar.zst")).expect("open"))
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

/// The header of a library for a machine that no heph runs on: 64-bit Linux on
/// RISC-V.
const ELSEWHERE: &[u8] = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\xf3\0";

/// A native plugin in `root` whose library is `library`.
fn native(root: &Path, library: &[u8], host: &Value, variants: &Value) -> PathBuf {
    std::fs::create_dir_all(root).expect("mkdir");
    std::fs::write(root.join("libp.so"), library).expect("write lib");
    let doc = serde_json::json!({
        "manifest": 1, "name": "p", "version": "1.0.0", "host": host,
        "entries": {"drivers": "lib"}, "assets": {"lib": variants},
    });
    let path = root.join("plugin.json");
    std::fs::write(&path, doc.to_string()).expect("write manifest");
    path
}

/// When the library is not for this machine, `pack` publishes the `requires`
/// that the manifest has, with a warning. A manifest without one is refused.
#[test]
fn pack_does_not_check_a_library_it_cannot_open() {
    let this = Platform::host();
    // In platform order, as a parsed manifest has them and as the error lists
    // them.
    let platforms = [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];
    let others: Vec<_> = platforms
        .iter()
        .filter(|(os, arch)| Platform::new(*os, *arch) != this)
        .collect();
    let variants: Value = others
        .iter()
        .map(|(os, arch)| serde_json::json!({"local": "libp.so", "os": os, "arch": arch}))
        .collect();
    let places: Vec<_> = others
        .iter()
        .map(|(os, arch)| format!("{os}/{arch}"))
        .collect();
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    let library = root.join("libp.so");
    let riscv = "linux/machine 243 of 64 bits";
    for (variants, why, on) in [
        (
            variants,
            format!("asset lib has no variant for {this}"),
            places.join(" or "),
        ),
        (
            serde_json::json!([{"local": "libp.so"}]),
            format!(
                "{}: it is built for {riscv}, and this heph runs on {this}. Use the plugin's \
                 build for {this}",
                library.display()
            ),
            riscv.to_owned(),
        ),
    ] {
        let requires = serde_json::json!({"protocol": [1, 9], "needs": ["later.thing"]});
        let host = serde_json::json!({"name": "core.native", "requires": requires});
        let path = native(&root, ELSEWHERE, &host, &variants);
        let who = format!("plugin \"p\" (manifest {})", path.display());
        let opts = opts(&root);
        let packed = pack(&path, &opts).expect("packs");
        assert_eq!(
            packed.warnings,
            [format!(
                "warning: {who}: host.requires was not checked against the library: {why}"
            )]
        );
        let text = std::fs::read_to_string(&packed.manifest).expect("read");
        let doc: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(doc["host"], host);
        std::fs::remove_dir_all(&opts.out).expect("clear dist");

        let host = serde_json::json!({"name": "core.native"});
        let path = native(&root, ELSEWHERE, &host, &variants);
        let err = pack(&path, &opts).expect_err("nothing to publish");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "{who}: host core.native has no requires, and pack cannot read it from the \
                 library: {why}. Pack on {on}"
            )
        );
        assert!(!opts.out.exists(), "nothing written");
    }
}

/// A native plugin's library at a url is refused, because `pack` publishes no
/// library that it was not given. That holds when only the library of another
/// platform is at a url, and when the manifest says what the library requires.
#[test]
fn pack_refuses_a_url_for_a_library() {
    let this = Platform::host();
    let sum = format!("sha256:{}", "a".repeat(64));
    let at_url = serde_json::json!({"url": "https://h/libp.so", "checksum": sum});
    let mut elsewhere = at_url.clone();
    let mac = this.os == "darwin";
    elsewhere["os"] = if mac { "linux" } else { "darwin" }.into();
    elsewhere["arch"] = "arm64".into();
    let local = serde_json::json!({
        "local": "libp.so", "os": this.os.as_str(), "arch": this.arch.as_str(),
    });
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    for variants in [
        serde_json::json!([at_url]),
        serde_json::json!([local, elsewhere]),
    ] {
        for host in [
            serde_json::json!({"name": "core.native"}),
            serde_json::json!({"name": "core.native", "requires": {"protocol": [1, 1]}}),
        ] {
            let path = native(&root, ELSEWHERE, &host, &variants);
            let err = pack(&path, &opts(&root)).expect_err("refused");
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "plugin \"p\" (manifest {}): asset lib is the plugin's library and has a url; \
                     pack reads what the library requires from the file, so name it with local",
                    path.display()
                )
            );
            assert!(!root.join("dist").exists(), "nothing written");
        }
    }
}

/// Only a manifest from disk may leave out a `requires`, and only that of
/// `core.native`.
#[test]
fn a_manifest_from_disk_may_leave_requires_to_the_library() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    let checksum = format!("sha256:{}", "0".repeat(64));
    let url = serde_json::json!([{"url": "https://h/lib", "checksum": checksum}]);
    let local = serde_json::json!([{"local": "libp.so"}]);
    let parsed = |host: &str, variants: &Value, origin| {
        let host = serde_json::json!({"name": host});
        let path = native(&root, ELSEWHERE, &host, variants);
        let bytes = std::fs::read(path).expect("read");
        manifest::parse_manifest_bytes(&bytes, "m", origin).map_err(|e| e.to_string())
    };
    assert_eq!(
        parsed("core.native", &url, ManifestOrigin::Url).unwrap_err(),
        "plugin \"p\" (manifest m): host core.native has no requires; heph tool probe-native \
         <library> prints the requires of a built library"
    );
    for origin in [ManifestOrigin::Pack, ManifestOrigin::Path] {
        assert_eq!(
            parsed("buildfile.starlark", &local, origin).unwrap_err(),
            "plugin \"p\" (manifest m): host buildfile.starlark has no requires"
        );
        parsed("core.native", &local, origin).expect("the library says it");
    }
}

/// `pack` refuses a `requires` that no heph loads when it cannot read the right
/// one from the library. The version string from before the plugin protocol is
/// such a `requires`.
#[test]
fn pack_refuses_a_version_as_requires() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    let variants = serde_json::json!([{"local": "libp.so"}]);
    for requires in [serde_json::json!("0.28.0"), serde_json::json!({"later": 1})] {
        let host = serde_json::json!({"name": "core.native", "requires": requires});
        let path = native(&root, ELSEWHERE, &host, &variants);
        let opts = opts(&root);
        let err = format!("{:#}", pack(&path, &opts).expect_err("a version"));
        let start = format!(
            "plugin \"p\" (manifest {}): host.requires is {requires}, which is not what heph \
             reads there, and pack cannot read it from the library: ",
            path.display()
        );
        assert!(err.starts_with(&start), "{err}");
        assert!(err.contains(". Leave requires out, and pack on "), "{err}");
        assert!(!opts.out.exists(), "nothing written");
    }
}

/// A file that is not a library on any platform is not published, whatever the
/// manifest says of it.
#[test]
fn pack_refuses_what_is_no_library() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    let host = serde_json::json!({"name": "core.native", "requires": {"protocol": [1, 1]}});
    let variants = serde_json::json!([{"local": "libp.so"}]);
    let path = native(&root, b"not a library", &host, &variants);
    let opts = opts(&root);
    let err = pack(&path, &opts).expect_err("no library");
    assert_eq!(
        format!("{err:#}"),
        format!(
            "plugin \"p\" (manifest {}): reading what the library requires: {}: it is not a \
             shared library, or it is damaged. Give the path of the library that the plugin's \
             build made",
            path.display(),
            root.join("libp.so").display()
        )
    );
    assert!(!opts.out.exists(), "nothing written");
}

/// A native plugin whose `entries` name every credential and cache kind
/// (`presenters`, `sources`, `cache_backends`) publishes them as written,
/// and the published manifest parses back with each kind on its host.
#[test]
fn pack_keeps_credential_and_cache_entries() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path().join("p");
    std::fs::create_dir_all(&root).expect("mkdir");
    std::fs::write(root.join("libp.so"), ELSEWHERE).expect("write lib");
    std::fs::write(
        root.join("plugin.json"),
        r#"{"manifest": 1, "name": "p", "version": "1.0.0",
            "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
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
             functions, hooks, runners, presenters, sources, cache_backends, hosts, or a heph \
             that knows it"
        ),
        "{err}"
    );
    assert!(!opts.out.exists(), "nothing written");
}

/// `list` and `check` show the description, so the published manifest needs it.
#[test]
fn pack_keeps_the_description() {
    let (_dir, root) = dev(r#"{"src": [{"local": "src"}]}"#);
    let manifest = root.join("plugin.json");
    let text = std::fs::read_to_string(&manifest).expect("read");
    let text = text.replacen('{', r#"{"description": "Greets", "#, 1);
    std::fs::write(&manifest, text).expect("write");
    let packed = pack(&manifest, &opts(&root)).expect("packs");
    let text = std::fs::read_to_string(&packed.manifest).expect("read");
    let doc: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["description"], "Greets");
}

/// An asset at an absolute `https` url is published as written, `executable`
/// included, beside the packed `local` ones. That holds too when only some of
/// its platforms are at a url.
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
    assert_eq!(doc["assets"]["src"][0]["url"], "plugin-p-src.tar.zst");
    assert_eq!(doc["assets"]["tool"], serde_json::json!([at_url]));
    assert_eq!(
        doc["assets"]["both"][0]["url"],
        "plugin-p-both_darwin_arm64.zst"
    );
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
        "pack: assets b and b_linux_amd64 both write plugin-p-b_linux_amd64.zst; rename one"
    );
}
