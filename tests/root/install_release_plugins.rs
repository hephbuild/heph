//! What `scripts/install-release-plugins.py` writes and removes, run on a
//! release that this test makes up, with the script's `fetch` replaced.
//!
//! Needs `python3` on `PATH` (the devenv shell provides it, locally and in CI).

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use hengine::engine::plugin_manifest::Platform;
use serde_json::json;
use sha2::Digest as _;

/// The names a release publishes for `plugin`, here alone.
fn manifest_file(plugin: &str) -> String {
    format!("plugin-{plugin}.json")
}

fn library_file(plugin: &str, platform: &Platform) -> String {
    let Platform { os, arch } = platform;
    format!("plugin-{plugin}-lib_{os}_{arch}.zst")
}

const VERSION: &str = "v1.2.3";

/// Runs the script's `main` on what is served: argv is the script, the bodies
/// by url (the release's by its tag), then the script's own arguments. A url
/// that is not served ends the run with a `KeyError`.
const RUN: &str = "
import json, runpy, sys
script = runpy.run_path(sys.argv[1])
served = json.loads(sys.argv[2])
fetch = lambda url, accept=None: served[url.removeprefix(script['API'])].encode()
script['main'].__globals__['fetch'] = fetch
sys.argv = sys.argv[2:]
script['main']()
";

type Files = BTreeMap<String, String>;

fn checksum(bytes: &str) -> String {
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// What a release of the plugin `x` with `assets` serves: its manifest, the
/// sidecar and `files`, each at a url beside the manifest.
fn release(assets: &serde_json::Value, files: &[(&str, &str)]) -> Files {
    let manifest = json!({"manifest": 1, "name": "x", "assets": assets}).to_string();
    let mut named = Files::from([(
        format!("{}.sha256", manifest_file("x")),
        checksum(&manifest),
    )]);
    named.insert(manifest_file("x"), manifest);
    named.extend(
        files
            .iter()
            .map(|(n, b)| ((*n).to_owned(), (*b).to_owned())),
    );

    let url = |name: &str| format!("https://dl/{name}");
    let listed: Vec<_> = named
        .keys()
        .map(|name| json!({"name": name, "browser_download_url": url(name)}))
        .collect();
    let mut served: Files = named.iter().map(|(n, b)| (url(n), b.clone())).collect();
    served.insert(VERSION.to_owned(), json!({"assets": listed}).to_string());
    served
}

fn install(served: &Files, dest: &Path) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install-release-plugins.py");
    Command::new("python3")
        .args(["-I", "-c", RUN])
        .arg(script)
        .arg(json!(served).to_string())
        .args(["--version", VERSION, "--dest"])
        .arg(dest)
        .output()
        .expect("running python3 (the devenv shell provides it)")
}

/// The plugin directory's files, by name.
fn installed(dest: &Path) -> Files {
    std::fs::read_dir(dest.join("x"))
        .expect("the plugin's directory")
        .map(|entry| {
            let entry = entry.expect("entry");
            let body = std::fs::read_to_string(entry.path()).expect("read");
            (entry.file_name().into_string().expect("utf-8"), body)
        })
        .collect()
}

/// An install that a refused one must leave as it is.
fn earlier_install(dest: &Path) -> Files {
    let files = Files::from([
        (manifest_file("x"), "the earlier manifest".to_owned()),
        (
            library_file("x", &Platform::host()),
            "the earlier library".to_owned(),
        ),
    ]);
    std::fs::create_dir(dest.join("x")).expect("mkdir");
    for (name, body) in &files {
        std::fs::write(dest.join("x").join(name), body).expect("write");
    }
    files
}

/// Installs `served` over an earlier install, and where there is none. Both fail
/// with `said`: the earlier install stays as it was, the other place stays empty.
fn assert_refused(served: &Files, said: &str) {
    let (over, fresh) = (tempfile::tempdir(), tempfile::tempdir());
    let (over, fresh) = (over.expect("tempdir"), fresh.expect("tempdir"));
    let before = earlier_install(over.path());
    for dest in [over.path(), fresh.path()] {
        let ran = install(served, dest);
        let stderr = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with(&format!("error: {said}")), "{stderr}");
    }
    assert_eq!(installed(over.path()), before);
    let left = std::fs::read_dir(fresh.path()).expect("read_dir").count();
    assert_eq!(left, 0, "wrote into an empty plugin root");
}

/// This machine's variant is written, beside the manifest and its checksum, and
/// no other is even fetched. A file of an earlier release goes; one that the
/// script did not write stays.
#[test]
fn installs_this_machines_variant() {
    let me = Platform::host();
    let mut variants = Vec::new();
    for (os, arch) in [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")] {
        let library = library_file("x", &Platform::new(os, arch));
        let body = format!("the {os}/{arch} library");
        variants.push(json!({"os": os, "arch": arch, "url": library, "checksum": checksum(&body)}));
    }
    let library = library_file("x", &me);
    let body = format!("the {me} library");
    let served = release(&json!({"lib": variants}), &[(&library, &body)]);

    let dest = tempfile::tempdir().expect("tempdir");
    earlier_install(dest.path());
    let old = library_file("x", &Platform::new("old", "variant"));
    for name in [&old, "x.so", "notes.txt"] {
        std::fs::write(dest.path().join("x").join(name), "there before").expect("write");
    }
    let ran = install(&served, dest.path());
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let manifest = &served[&format!("https://dl/{}", manifest_file("x"))];
    let want = Files::from([
        (library, body),
        (manifest_file("x"), manifest.clone()),
        (
            format!("{}.sha256", manifest_file("x")),
            format!("{}\n", checksum(manifest)),
        ),
        ("x.so".to_owned(), "there before".to_owned()),
        ("notes.txt".to_owned(), "there before".to_owned()),
    ]);
    assert_eq!(installed(dest.path()), want);
}

/// One wrong asset is enough to refuse the install, though the others are right.
/// So is a manifest that is not the published one.
#[test]
fn a_checksum_mismatch_writes_nothing() {
    let assets = json!({
        "a": [{"url": "a.zst", "checksum": checksum("a")}],
        "b": [{"url": "b.zst", "checksum": checksum("b")}],
    });
    let served = release(&assets, &[("a.zst", "a"), ("b.zst", "cut sho")]);
    assert_refused(&served, "b.zst: checksum mismatch");

    let mut served = release(&assets, &[("a.zst", "a"), ("b.zst", "b")]);
    let manifest = manifest_file("x");
    served.insert(format!("https://dl/{manifest}.sha256"), checksum("another"));
    assert_refused(&served, &format!("{manifest}: checksum mismatch"));
}

/// A url that would be written outside the plugin's directory is refused before
/// anything is fetched for it.
#[test]
fn a_url_that_is_no_sibling_is_refused() {
    for url in ["../lib.zst", "sub/lib.zst", "/lib.zst", ".."] {
        let served = release(
            &json!({"lib": [{"url": url, "checksum": checksum("lib")}]}),
            &[],
        );
        let said = format!(
            "{}: asset 'lib' url '{url}' is not a file beside the manifest",
            manifest_file("x")
        );
        assert_refused(&served, &said);
    }
}
