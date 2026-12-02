//! `heph run --env K=V` at the process boundary (target annotations spec,
//! D15, I4): the flag as an editor's row sends it (`"--env", "K=V"`, two argv
//! elements) reaches the entrypoint's program, and every refusal names what
//! it refused: a build target, a `-e` query, a multi-target selection and a
//! `HEPH_*` name.
//!
//! Drives the built `heph` binary: what is under test is the command line and
//! the exit. That the variable reaches neither heph's process nor a dep's
//! `pass_env`, and no hash, is `crates/e2e`'s `entrypoint::run_env_flag`.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn workspace() -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        ws.path().join(".hephconfig2"),
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    )
    .expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(
        ws.path().join("p/BUILD"),
        r#"target(name = "ep", driver = "bash", entrypoint = True, run = "echo \"k=$K v=$V\"", labels = ["both"])
target(name = "b", driver = "bash", run = "echo built > $OUT", out = "b.txt", labels = ["both"])
"#,
    )
    .expect("write p/BUILD");
    ws
}

fn run(ws: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home)
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env_remove("K")
        .env_remove("V")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(out: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Both spellings, repeated, reach the program; nothing else is on stdout.
#[test]
fn run_env_reaches_the_entrypoint() {
    let ws = workspace();
    let home = tempfile::tempdir().expect("home");
    let out = run(
        ws.path(),
        home.path(),
        &[
            "run",
            "--raw",
            "--env",
            "K=from-flag",
            "--env=V=a=b",
            "//p:ep",
        ],
    );
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "k=from-flag v=a=b\n",
        "{}",
        describe(&out)
    );
}

/// Each refusal fails the run and names what it refused.
#[test]
fn run_env_refusals_name_the_target_or_selection() {
    let ws = workspace();
    let home = tempfile::tempdir().expect("home");
    for (args, named) in [
        // A build target: decided from its resolved def.
        (&["run", "--env", "K=V", "//p:b"][..], "//p:b is not one"),
        // A `-e` query, even one naming a single entrypoint.
        (&["run", "--env", "K=V", "-e", "//p:ep"], "-e '//p:ep'"),
        // A multi-target selection.
        (&["run", "--env", "K=V", "both", "//p/..."], "//p/..."),
        // heph's own settings.
        (&["run", "--env", "HEPH_CACHE=0", "//p:ep"], "HEPH_CACHE"),
        (&["run", "--env", "NOVALUE", "//p:ep"], "expected K=V"),
    ] {
        let out = run(ws.path(), home.path(), args);
        assert!(!out.status.success(), "{args:?}: {}", describe(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(named), "{args:?}: {}", describe(&out));
        // A selection refused before it resolves says what to write instead.
        if args.contains(&"-e") || args.contains(&"both") {
            assert!(
                stderr
                    .contains("Name one entrypoint by address, e.g. `heph run --env K=V //pkg:t`"),
                "{args:?}: {}",
                describe(&out)
            );
        }
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("k="),
            "{args:?}: the entrypoint never ran: {}",
            describe(&out)
        );
    }
}
