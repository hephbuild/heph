//! `HEPH_ADDED_CAS` reaches a run. heph reads the variable when it starts, so
//! only a test that starts the binary can show this. The tests of what each mode
//! does are in `execrunner`'s `machine` and in `crates/e2e`'s `added_cas*`.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Bytes with the shape of a certificate. heph checks nothing else.
const CA: &str =
    "-----BEGIN CERTIFICATE-----\nMBQwEgIBAQYDVR0TAQH/BAUwAwEB/w==\n-----END CERTIFICATE-----\n";

fn run(ws: &Path, mode: &str) -> Output {
    let home = tempfile::tempdir().expect("home");
    let ca = ws.join("ca.pem");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(["run", "//p:t"])
        .current_dir(ws)
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env("HEPH_ADDED_CAS", mode)
        .env("SSL_CERT_FILE", ca)
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

/// The target uses `bash`, and fails if it does not get the variable that the
/// options of `exec` name.
#[test]
fn the_variable_turns_the_cas_on_and_off_and_a_typo_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    let got = ws.path().join("got.txt");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("ca.pem", CA);
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: bash\n  - builtin: exec\n    options:\n      caVariables: [TOOL_CA]\n",
    );
    write(
        "p/BUILD",
        &format!(
            "target(name = \"t\", driver = \"bash\", out = [], cache = False, run = '''echo \"at ${{SSL_CERT_FILE:-none}}\" > {}; [ \"${{TOOL_CA:-}}\" = \"${{SSL_CERT_FILE:-}}\" ]''')\n",
            got.display()
        ),
    );
    for (mode, bundle) in [("on", true), ("off", false), ("", true)] {
        let out = run(ws.path(), mode);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{mode:?}: {stderr}");
        let text = std::fs::read_to_string(&got).expect("the target ran");
        assert_eq!(text.contains("/machine/"), bundle, "{mode:?}: {text}");
        assert_eq!(text == "at none\n", !bundle, "{mode:?}: {text}");
        std::fs::remove_file(&got).expect("remove");
    }
    let out = run(ws.path(), "of");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "heph ran with a mode it does not know"
    );
    assert!(
        stderr.contains("HEPH_ADDED_CAS is \"of\": it can be `on` or `off`"),
        "{stderr}"
    );
    assert!(!got.exists());
}
