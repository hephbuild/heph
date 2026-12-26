//! `pluginmanifest_contract`: what `tools/pluginmanifest` writes is what heph
//! reads.
//!
//! The release manifests are written by a Go program and read by heph's strict
//! parser, which refuses an unknown field or a missing checksum, and skips an
//! unknown kind. Nothing else connects the two: a field renamed on one side
//! ships a release no heph loads, a kind one that provides nothing. So this runs the generator, with `heph tool
//! probe-native` stubbed, and parses its output the way `register_plugins`
//! does. It also runs the generator's own Go tests, which no other CI job runs.
//!
//! Needs `go` on `PATH` (the devenv shell provides it, locally and in CI).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hengine::engine::plugin_manifest::{
    EntryKind, ManifestOrigin, Platform, VariantSource, parse_manifest_bytes,
};

fn tool_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/pluginmanifest")
}

fn go(args: &[&str]) -> std::process::Output {
    Command::new("go")
        .args(args)
        .current_dir(tool_dir())
        .output()
        .expect("running go (the devenv shell provides it)")
}

/// A stand-in for `heph` that answers `tool probe-native` the way a real
/// library would.
fn fake_heph(dir: &Path, abi: &str, kinds: &str) -> PathBuf {
    let bin = dir.join("heph");
    std::fs::write(
        &bin,
        format!("#!/bin/sh\necho '{{\"abi\":\"{abi}\",\"kinds\":{kinds}}}'\n"),
    )
    .expect("write fake heph");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    bin
}

#[test]
fn pluginmanifest_contract() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir(&dist).expect("mkdir dist");

    // Every platform heph ships, as the `manifests` job downloads them: this
    // machine's with a `.zst` beside it, the others plain.
    let me = Platform::host();
    for platform in [
        Platform::new("darwin", "arm64"),
        Platform::new("linux", "amd64"),
        Platform::new("linux", "arm64"),
    ] {
        let ext = if platform.os == "darwin" {
            "dylib"
        } else {
            "so"
        };
        let file = dist.join(format!(
            "heph-x-plugin_{}_{}.{ext}",
            platform.os, platform.arch
        ));
        std::fs::write(&file, platform.to_string()).expect("write library");
        if platform == me {
            std::fs::write(file.with_extension(format!("{ext}.zst")), "zst").expect("write zst");
        }
    }

    let heph = fake_heph(
        tmp.path(),
        "9.8.7",
        r#"["providers","drivers","functions"]"#,
    );
    let out = dist.join("heph-x-plugin.json");
    let run = go(&[
        "run",
        ".",
        "-heph",
        heph.to_str().expect("utf-8 path"),
        "-name",
        "x",
        "-version",
        "1.0.0",
        "-from-dir",
        dist.to_str().expect("utf-8 path"),
        "-prefix",
        "heph-x-plugin",
        "-out",
        out.to_str().expect("utf-8 path"),
    ]);
    assert!(
        run.status.success(),
        "pluginmanifest failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    let bytes = std::fs::read(&out).expect("read manifest");
    let manifest = parse_manifest_bytes(&bytes, "heph-x-plugin.json", ManifestOrigin::Url)
        .unwrap_or_else(|e| {
            panic!(
                "heph refuses what pluginmanifest wrote: {e}\n{}",
                String::from_utf8_lossy(&bytes)
            )
        });
    let warnings = manifest.check_publishable(None).expect("publishable");
    assert!(warnings.is_empty(), "publish warnings: {warnings:?}");

    let host = manifest.host.as_ref().expect("a default host");
    assert_eq!(host.name, "core.native");
    // `requires` is the ABI the library reports, verbatim.
    assert_eq!(host.requires, serde_json::json!("9.8.7"));
    let kinds: Vec<EntryKind> = manifest.entries.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            EntryKind::Providers,
            EntryKind::Drivers,
            EntryKind::Functions
        ]
    );
    assert!(
        manifest.entries.iter().all(|e| e.path.as_str() == "lib"),
        "every entry names the library: {:?}",
        manifest.entries
    );

    let lib = &manifest.assets["lib"];
    assert_eq!(lib.variants().count(), 3, "one variant per platform");
    let mine = lib.select(&me).expect("this platform selects a variant");
    match &mine.source {
        VariantSource::Url { url, encoding, .. } => {
            assert!(
                url.ends_with(".zst") && !url.contains('/'),
                "relative .zst url: {url}"
            );
            assert_eq!(encoding, "zstd");
        }
        other => panic!("a release variant is a url: {other:?}"),
    }
    // The sidecar is the value a `url:` entry pins: `sha256:<64 hex>`.
    let sidecar =
        std::fs::read_to_string(dist.join("heph-x-plugin.json.sha256")).expect("read sidecar");
    let hex = sidecar
        .trim()
        .strip_prefix("sha256:")
        .expect("sha256: prefix");
    assert!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "sidecar: {sidecar:?}"
    );

    // The generator's own tests, which no other CI job runs.
    let test = go(&["test", "./..."]);
    assert!(
        test.status.success(),
        "go test in tools/pluginmanifest failed:\n{}{}",
        String::from_utf8_lossy(&test.stdout),
        String::from_utf8_lossy(&test.stderr)
    );
}
