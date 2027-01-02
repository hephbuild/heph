//! `heph run <addr> --endpoint <name>=<port>` and `--invocation <ID>` at the
//! process boundary. Each refusal exits 1 (a malformed flag, 2) before the tool
//! starts. A run says what it bound on stderr as it starts, and nothing under
//! `--raw`. A flag after `--` is the target's argument, never heph's.
//!
//! Drives the built `heph` binary: the selection checks, the start lines and
//! the `--` split all live in the command, not in the engine (whose side is
//! `crates/e2e/tests/e2e/endpoints.rs` and `crates/e2e/tests/entrypoint.rs`).

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `ep` prints its arguments, then the address its one endpoint renders to.
/// `two` declares `a` on 1234 and `b` on 1235. `built` is no entrypoint.
/// Both entrypoints carry the label `eps`, so `eps //p` selects two.
const BUILD: &str = r#"
target(name = "ep", driver = "bash", entrypoint = True, args = True, labels = ["eps"],
    run = "printf '<%s>' \"$@\"; echo; echo at ${endpoint:debug}",
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)})
target(name = "two", driver = "bash", entrypoint = True, labels = ["eps"],
    run = "echo ${endpoint:a} ${endpoint:b}",
    endpoints = {"a": heph.core.endpoint(protocol = "delve", port = 1234),
                 "b": heph.core.endpoint(protocol = "v8-inspector", port = 1235)})
target(name = "built", driver = "bash", run = "echo x > $OUT", out = "o.txt")
"#;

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
        .env("HEPH_ADDED_CAS", "off")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn describe(args: &[&str], out: &Output) -> String {
    format!(
        "heph {args:?}\nexit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.status.code(),
        stdout(out),
        stderr(out)
    )
}

/// Each `--endpoint` refusal exits 1 with its reason on stderr, and the tool
/// never starts (nothing on stdout): a selection of more than one target, a
/// name given twice, a name the target does not declare (listing the ones
/// it does), two endpoints on one port whether both are given or one keeps
/// its default, and a target that is no entrypoint.
#[test]
fn endpoint_refusals() {
    let ws = workspace();
    let cases: [(&[&str], &[&str]); 7] = [
        (
            &["run", "eps", "//p", "--endpoint", "debug=41234"],
            &[
                "--endpoint debug binds an endpoint of the one entrypoint being run",
                "is a selection; name one address",
            ],
        ),
        (
            &["run", "eps", "//p", "--invocation", "x"],
            &[
                "--invocation x names the sandbox of the one entrypoint being run",
                "is a selection; name one address",
            ],
        ),
        (
            &[
                "run",
                "//p:ep",
                "--endpoint",
                "debug=1",
                "--endpoint",
                "debug=2",
            ],
            &["--endpoint debug is given twice (1 and 2)"],
        ),
        (
            &["run", "//p:ep", "--endpoint", "nope=41234"],
            &[
                "//p:ep: --endpoint nope=41234 names an endpoint the target does not declare",
                "it declares only `debug`",
            ],
        ),
        (
            &["run", "//p:two", "--endpoint", "a=1235"],
            &["endpoints `a` (by --endpoint) and `b` (by default) would both bind port 1235"],
        ),
        (
            &["run", "//p:two", "--endpoint", "a=7", "--endpoint", "b=7"],
            &["endpoints `a` (by --endpoint) and `b` (by --endpoint) would both bind port 7"],
        ),
        (
            &["run", "//p:built", "--endpoint", "debug=41234"],
            &["//p:built is not one: drop --endpoint"],
        ),
    ];
    for (args, needles) in cases {
        let out = run(ws.path(), args);
        let what = describe(args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert_eq!(stdout(&out), "", "the tool ran: {what}");
        let err = stderr(&out);
        for n in needles {
            assert!(err.contains(n), "{n:?} missing: {what}");
        }
    }
}

/// An `--invocation` ID outside `[a-z0-9_-]{1,64}` is a usage error: exit 2,
/// naming what is wrong with it, before anything builds.
#[test]
fn invocation_id_case() {
    let ws = workspace();
    let args = ["run", "//p:ep", "--invocation", "Vsc"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(2), "{what}");
    assert_eq!(stdout(&out), "", "{what}");
    assert!(
        stderr(&out).contains(r#"invalid invocation ID "Vsc": it has an upper-case letter"#),
        "{what}"
    );
}

/// An address whose BUILD file fails to evaluate, run with an
/// entrypoint-only flag, reports the evaluation error: not a "drop
/// --invocation" refusal that would hide why it did not resolve.
#[test]
fn entrypoint_flags_show_an_evaluation_error() {
    let ws = workspace();
    std::fs::create_dir_all(ws.path().join("q")).expect("mkdir q");
    std::fs::write(
        ws.path().join("q/BUILD"),
        "fail(\"q-build-does-not-evaluate\")\n",
    )
    .expect("write q/BUILD");
    let cases: [&[&str]; 3] = [
        &["run", "//q:t", "--invocation", "x"],
        &["run", "//q:t", "--endpoint", "debug=41234"],
        &["run", "//q:t", "--invocation", "x", "--prepare"],
    ];
    for args in cases {
        let out = run(ws.path(), args);
        let what = describe(args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        let err = stderr(&out);
        assert!(err.contains("q-build-does-not-evaluate"), "{what}");
        assert!(!err.contains("is not one: drop --"), "{what}");
    }
}

/// The run says what it bound as it starts, on stderr: one line per
/// endpoint, a default one included, and with `--invocation` where the
/// sandbox is. Under `--raw` the tool runs as bound but heph prints none of
/// it. Matched on the message, not the log prefix the line is rendered with.
#[test]
fn run_says_what_it_bound() {
    let ws = workspace();

    let args = [
        "run",
        "//p:ep",
        "--endpoint",
        "debug=41234",
        "--invocation",
        "inv1",
    ];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert_eq!(stdout(&out), "<>\nat 127.0.0.1:41234\n", "{what}");
    let err = stderr(&out);
    assert!(
        err.contains("endpoint debug (delve) at 127.0.0.1:41234"),
        "{what}"
    );
    let line = err
        .lines()
        .find(|l| l.contains("invocation inv1 in "))
        .unwrap_or_else(|| panic!("no invocation line: {what}"));
    assert!(line.ends_with("__invoke/ep/id-inv1"), "{what}");

    // Every endpoint, at its default; no invocation line without an ID.
    let args = ["run", "//p:two"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let err = stderr(&out);
    for n in [
        "endpoint a (delve) at 127.0.0.1:1234",
        "endpoint b (v8-inspector) at 127.0.0.1:1235",
    ] {
        assert!(err.contains(n), "{n:?} missing: {what}");
    }
    assert!(!err.contains("invocation "), "{what}");

    // `--raw`: bound all the same, said nowhere.
    let args = [
        "run",
        "//p:ep",
        "--raw",
        "--endpoint",
        "debug=41234",
        "--invocation",
        "inv1",
    ];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert_eq!(stdout(&out), "<>\nat 127.0.0.1:41234\n", "{what}");
    let err = stderr(&out);
    for n in ["endpoint debug", "invocation inv1"] {
        assert!(!err.contains(n), "{n:?} printed under --raw: {what}");
    }
}

/// A `heph run` flag before `--` is heph's, and after it the target's
/// argument, untouched. Each row is a flag and the text that stdout or stderr
/// shows when heph takes it. That text appears only when the flag comes before
/// `--`. After `--`, the target prints the flag as its arguments. A row's
/// `lead` is heph's flags in both places (`--prepare` needs `--invocation`). A
/// flag that runs nothing (`--prepare`) leaves the target silent when heph
/// takes it.
#[test]
fn run_flags_before_double_dash() {
    struct Row {
        lead: &'static [&'static str],
        flag: &'static [&'static str],
        /// Output (stdout or stderr) that appears only when heph takes the flag.
        taken: &'static str,
        /// Whether the target runs when heph takes the flag.
        runs: bool,
    }
    let rows = [
        Row {
            lead: &[],
            flag: &["--endpoint", "debug=41235"],
            taken: "127.0.0.1:41235",
            runs: true,
        },
        Row {
            lead: &[],
            flag: &["--invocation", "x"],
            taken: "invocation x in ",
            runs: true,
        },
        Row {
            lead: &["--invocation", "x"],
            flag: &["--prepare"],
            taken: "sandbox: ",
            runs: false,
        },
    ];
    let ws = workspace();
    for row in &rows {
        let before: Vec<&str> = ["run", "//p:ep"]
            .iter()
            .chain(row.lead)
            .chain(row.flag)
            .copied()
            .collect();
        let out = run(ws.path(), &before);
        let what = describe(&before, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        if row.runs {
            assert!(
                stdout(&out).starts_with("<>\n"),
                "the target got args: {what}"
            );
        } else {
            assert!(!stdout(&out).contains('<'), "the target ran: {what}");
        }
        assert!(
            format!("{}{}", stdout(&out), stderr(&out)).contains(row.taken),
            "heph did not take it: {what}"
        );

        let after: Vec<&str> = ["run", "//p:ep"]
            .iter()
            .chain(row.lead)
            .chain(&["--"])
            .chain(row.flag)
            .copied()
            .collect();
        let out = run(ws.path(), &after);
        let what = describe(&after, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        let args: String = row.flag.iter().map(|a| format!("<{a}>")).collect();
        assert!(
            stdout(&out).starts_with(&format!("{args}\n")),
            "the target did not get them: {what}"
        );
        assert!(
            !format!("{}{}", stdout(&out), stderr(&out)).contains(row.taken),
            "heph took it after `--`: {what}"
        );
    }
}
