//! `plugin_scripts_contract`: what programs apart from heph make of its plugins: the JSON that they
//! read, and `scripts/install-release-plugins.py`, which installs those of a release.

use std::path::Path;
use std::process::{Command, Output};

use hengine::engine::plugin_host::NativeProbe;

/// Runs `python` with the script's globals as `script`.
fn with_the_installer(python: &str, args: &[&str]) -> Output {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let start = "import runpy, sys\nscript = runpy.run_path(sys.argv[1])\n";
    let mut command = Command::new("python3");
    command.args(["-I", "-c", &format!("{start}{python}")]);
    command.arg(root.join("scripts/install-release-plugins.py"));
    command.args(args).output().expect("running python3")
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
    let released = "crates/engine/src/engine/plugin_load/manifest/testdata";
    let released = root.join(released).join("released_before_protocol.json");
    let released = std::fs::read_to_string(released).expect("a released manifest");
    let string = r#"{"manifest": 1, "host": {"name": "core.native", "requires": "0.28.0"}}"#;
    let reads = "script['local_downloads']('go.json', sys.argv[2], 'https://x/go.json', ('', ''))";
    for manifest in [released.as_str(), string] {
        let ran = with_the_installer(reads, &[manifest]);
        assert_eq!(ran.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&ran.stderr),
            "error: go.json was built before heph's plugin protocol, and heph refuses it now: \
             upgrade heph, or give a newer release with --version\n"
        );
    }
}

/// A release that `pack` made names its files otherwise than one from before. Each is installed over
/// the other, whose download goes, and what the user has there stays.
#[test]
fn a_release_replaces_the_one_before() {
    let dest = tempfile::tempdir().expect("tempdir");
    let plugin = dest.path().join("x");
    std::fs::create_dir(&plugin).expect("mkdir");
    std::fs::write(plugin.join("xy-lib.zst"), "").expect("write a file of the user's");
    let installs = r#"
import hashlib, json
sha = lambda data: "sha256:" + hashlib.sha256(data).hexdigest()
lib = sys.argv[3]
variant = {"os": "linux", "arch": "arm64", "url": lib, "encoding": "zstd", "checksum": sha(b"lib")}
manifest = json.dumps({"manifest": 1, "assets": {"lib": [variant]}}).encode()
at = "https://h.invalid/"
name = "heph-x-plugin.json"
files = {at + name: manifest, at + name + ".sha256": sha(manifest).encode(), at + lib: b"lib"}
install = script["install_one"]
install.__globals__["fetch"] = lambda url, **_: files[url]
assets = {name: at + name, name + ".sha256": at + name + ".sha256"}
install("x", assets, sys.argv[2], False, ("linux", "arm64"))
"#;
    for lib in [
        "heph-x-plugin_linux_arm64.so.zst",
        "x-lib_linux_arm64.zst",
        "heph-x-plugin_linux_arm64.so.zst",
    ] {
        let ran = with_the_installer(installs, &[dest.path().to_str().expect("UTF-8"), lib]);
        assert!(ran.status.success(), "{lib}: {ran:?}");
        let files = std::fs::read_dir(&plugin).expect("read the plugin's directory");
        let names = files.map(|f| {
            f.expect("an entry")
                .file_name()
                .into_string()
                .expect("UTF-8")
        });
        let mut names: Vec<_> = names.collect();
        names.sort();
        let mut wanted = vec![
            "heph-x-plugin.json",
            "heph-x-plugin.json.sha256",
            lib,
            "xy-lib.zst",
        ];
        wanted.sort_unstable();
        assert_eq!(names, wanted);
    }
}
