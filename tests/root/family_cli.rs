//! A family at the process boundary: the reads that need a def (`inspect
//! deps`, `inspect def`, `inspect hashin`) refuse an address that leaves a
//! required param unbound with the `FamilyUnbound` diagnostic and its
//! `--param` hint, never the raw error chain under it.
//!
//! Drives the built `heph` binary: the diagnostic is rendered by the command,
//! after the engine has finished.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `fam` is a family: `test` is required and has no default.
const BUILD: &str = r#"
target(name = "fam", driver = "bash", run = "echo ${param:test} > $OUT", out = "f.txt",
    params = {"test": heph.core.param()}, attach = ["a_test.go"])
"#;

/// Text that only an error chain carries: a frame naming a stage of
/// resolution.
const FRAMES: &[&str] = &["get spec", "get_spec", "get def", "get_def"];

fn workspace() -> hcore::fsutil::TempDir {
    let ws = hcore::fsutil::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), CONFIG).expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(ws.path().join("p/BUILD"), BUILD).expect("write p/BUILD");
    ws
}

fn run(ws: &Path, args: &[&str]) -> Output {
    let home = hcore::fsutil::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(args: &[&str], out: &Output) -> String {
    format!(
        "heph {args:?}\nexit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Each read that needs the def says the address is a family, which param
/// it lacks and how to give it one, and exits 1 with nothing on stdout.
#[test]
fn inspect_on_a_family_prints_the_family_diagnostic() {
    let ws = workspace();
    let commands: [&[&str]; 4] = [
        &["inspect", "deps", "//p:fam"],
        &["inspect", "def", "//p:fam"],
        &["inspect", "def", "--no-transitive", "//p:fam"],
        &["inspect", "hashin", "//p:fam"],
    ];
    for args in commands {
        let out = run(ws.path(), args);
        let what = describe(args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert!(out.stdout.is_empty(), "{what}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("//p:fam is a family: param `test` has no value"),
            "{what}"
        );
        assert!(
            stderr.contains("heph run --param test=<value> //p:fam"),
            "{what}"
        );
        for frame in FRAMES {
            assert!(!stderr.contains(frame), "chain frame `{frame}`\n{what}");
        }
    }
}
