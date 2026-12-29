//! `pluginmanifest_contract`: what `tools/pluginmanifest` writes is what heph
//! reads.
//!
//! The release manifests are written by a Go program and read by heph's strict
//! parser, which refuses an unknown field or a missing checksum, and skips an
//! unknown kind. Nothing else connects the two: a field renamed on one side
//! ships a release no heph loads, a kind one that provides nothing. So this runs the generator
//! and parses its output the way `register_plugins` does. It also runs the
//! generator's own Go tests, which no other CI job runs. A real library goes
//! the whole way in `crates/plugin-host/tests/library/packs.rs`, and that each
//! released plugin is what its crate declares is a test of that crate
//! (`plugin_testkit::release_manifest`).
//!
//! Needs `go` on `PATH` (the devenv shell provides it, locally and in CI).

use std::path::{Path, PathBuf};
use std::process::Command;

use hengine::engine::plugin_host::NativeProbe;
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

/// The JSON that plugin authors and `heph-bench` read, by its bytes: a bench's
/// heph may be of another commit than the bench.
#[test]
fn what_probe_native_prints() {
    let probe = NativeProbe {
        requires: serde_json::json!({"protocol": [1, 1]}),
        kinds: vec!["drivers"],
    };
    assert_eq!(
        serde_json::to_string(&probe).expect("JSON"),
        r#"{"requires":{"protocol":[1,1]},"kinds":["drivers"]}"#
    );
}

/// `scripts/install-release-plugins.py` refuses a release that heph would, before
/// it installs anything: in the form with `artifacts`, and with a version string.
#[test]
fn a_release_from_before_the_protocol_is_not_installed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("scripts/install-release-plugins.py");
    let released = "crates/engine/src/engine/plugin_load/manifest/testdata";
    let released = root.join(released).join("released_before_protocol.json");
    let released = std::fs::read_to_string(released).expect("a released manifest");
    let string = r#"{"manifest": 1, "host": {"name": "core.native", "requires": "0.28.0"}}"#;
    let reads = "import runpy, sys\n\
                 script = runpy.run_path(sys.argv[1])\n\
                 script['local_downloads']('go.json', sys.argv[2], 'https://x/go.json', ('', ''))";
    for manifest in [released.as_str(), string] {
        let mut python = Command::new("python3");
        python.args(["-I", "-c", reads]).arg(&script).arg(manifest);
        let ran = python.output().expect("running python3");
        assert_eq!(ran.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&ran.stderr),
            "error: go.json was built before heph's plugin protocol, and heph refuses it now: \
             upgrade heph, or give a newer release with --version\n"
        );
    }
}

#[test]
fn pluginmanifest_contract() {
    writes_what_heph_reads();

    // The generator's own tests, which no other CI job runs.
    let test = go(&["test", "./..."]);
    assert!(
        test.status.success(),
        "go test in tools/pluginmanifest failed:\n{}{}",
        String::from_utf8_lossy(&test.stdout),
        String::from_utf8_lossy(&test.stderr)
    );
}

fn writes_what_heph_reads() {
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

    // The plugin's crate, and a protocol with a second number.
    let declared = r#"{"kinds": ["providers", "drivers", "functions"], "needs": ["runtime_read"]}"#;
    std::fs::write(tmp.path().join("heph-plugin.json"), declared).expect("write declaration");
    let ledger = tmp.path().join("protocol.ledger");
    let lines = "1 0000000000000000 one\n2 0000000000000000 two\n";
    std::fs::write(&ledger, lines).expect("write ledger");
    let out = dist.join("heph-x-plugin.json");
    let run = go(&[
        "run",
        ".",
        "-crate",
        tmp.path().to_str().expect("utf-8 path"),
        "-ledger",
        ledger.to_str().expect("utf-8 path"),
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
    let requires = serde_json::json!({"protocol": [1, 2], "needs": ["runtime_read"]});
    assert_eq!(host.requires, requires);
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
}
