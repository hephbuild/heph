//! What programs outside heph rely on: the JSON that they read about a plugin, and
//! `scripts/install-release-plugins.py`, which installs the plugins of a release.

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

/// The exact bytes of the JSON that plugin authors and `heph-bench` read. They
/// must not change, because a bench may run a heph from another commit.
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

/// `scripts/install-release-plugins.py` refuses a release whose plugins heph
/// would refuse, before it installs anything. It recognizes such a release by
/// the names of its manifests.
#[test]
fn a_release_from_before_the_protocol_is_not_installed() {
    let installs = r#"
main = script["main"]
files = ["heph_linux_amd64", "heph-go-plugin.json", "heph-go-plugin.json.sha256"]
main.__globals__["release_assets"] = lambda _: dict.fromkeys(files, "https://h.invalid/")
sys.argv[1:] = ["--version", "v1", "--dest", sys.argv[2]]
main()
"#;
    let dest = tempfile::tempdir().expect("tempdir");
    let ran = with_the_installer(installs, &[dest.path().to_str().expect("UTF-8")]);
    assert_eq!(ran.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&ran.stderr),
        "error: the plugins of release v1 were built before heph's plugin protocol, and heph \
         refuses them now: upgrade heph, or give a newer release with --version\n"
    );
}

/// Releases that were made without `heph tool plugin pack` have other file names. An install removes
/// those files and the files of the previous release, and keeps the user's own files.
#[test]
fn a_release_replaces_the_one_before() {
    let dest = tempfile::tempdir().expect("tempdir");
    let plugin = dest.path().join("x");
    std::fs::create_dir(&plugin).expect("mkdir");
    for file in [
        "heph-x-plugin.json",
        "heph-x-plugin.json.sha256",
        "heph-x-plugin_linux_arm64.so.zst",
        "plugin-xy-lib.zst",
    ] {
        std::fs::write(plugin.join(file), "").expect("write a file of before");
    }
    let installs = r#"
import hashlib, json
sha = lambda data: "sha256:" + hashlib.sha256(data).hexdigest()
lib = sys.argv[3]
variant = {"os": "linux", "arch": "arm64", "url": lib, "encoding": "zstd", "checksum": sha(b"lib")}
manifest = json.dumps({"manifest": 1, "assets": {"lib": [variant]}}).encode()
at = "https://h.invalid/"
name = "plugin-x.json"
files = {at + name: manifest, at + name + ".sha256": sha(manifest).encode(), at + lib: b"lib"}
install = script["install_one"]
install.__globals__["fetch"] = lambda url, **_: files[url]
assets = {name: at + name, name + ".sha256": at + name + ".sha256"}
install("x", assets, sys.argv[2], False, ("linux", "arm64"))
"#;
    for lib in ["plugin-x-lib_linux_arm64.zst", "plugin-x-code.zst"] {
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
            "plugin-x.json",
            "plugin-x.json.sha256",
            lib,
            "plugin-xy-lib.zst",
        ];
        wanted.sort_unstable();
        assert_eq!(names, wanted);
    }
}
