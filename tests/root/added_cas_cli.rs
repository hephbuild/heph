//! `HEPH_ADDED_CAS` reaches a run, which only heph's own start can show: the
//! variable is read there. What each mode does is tested in `execrunner`'s `machine`
//! and `crates/e2e`'s `added_cas*`.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// A certificate's shape, which is all that heph looks at.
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

#[test]
fn the_variable_turns_the_cas_on_and_off_and_a_typo_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    let got = ws.path().join("got.txt");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("ca.pem", CA);
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    write(
        "p/BUILD",
        &format!(
            "target(name = \"t\", driver = \"bash\", out = [], cache = False, run = '''echo \"at ${{SSL_CERT_FILE:-none}}\" > {}''')\n",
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
    assert!(!out.status.success(), "a typo ran");
    assert!(
        stderr.contains("HEPH_ADDED_CAS is \"of\": it can be `on` or `off`"),
        "{stderr}"
    );
    assert!(!got.exists());
}
