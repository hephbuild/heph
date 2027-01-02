//! `heph run <addr> --invocation <ID> --prepare` at the process boundary: the
//! `PrepareEntry` record under `--json`, a `key: value` block without it,
//! progress on stderr, `run`'s exit codes, and each refusal.
//!
//! Drives the built `heph` binary: the flag checks, the record and the
//! printing live in the command. The engine's side (what it builds, that it
//! takes no lock and creates no sandbox, that the paths are the run's) is
//! `crates/e2e/tests/e2e/endpoints.rs`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `ep` declares `debug` (its program `:bin`) and `aux` (no program).
/// `fam` is a family, `broken` an entrypoint whose dep fails, `built` no
/// entrypoint; `ep` and `fam` carry the label `eps`.
const BUILD: &str = r#"
target(name = "bin", driver = "bash", run = "echo bin > $OUT", out = "bin")
target(name = "bad", driver = "bash", run = "echo dep-failed >&2; exit 3", out = "x")
target(name = "ep", driver = "bash", entrypoint = True, labels = ["eps"], deps = [":bin"],
    run = "echo ran ${endpoint:debug} ${endpoint:aux}",
    endpoints = {"debug": heph.core.endpoint(protocol = "gdb-remote", port = 2345, program = "//p:bin"),
                 "aux": heph.core.endpoint(protocol = "dap-x", port = 4711)})
target(name = "fam", driver = "bash", entrypoint = True, labels = ["eps"],
    run = "echo ran ${param:t}", params = {"t": heph.core.param()})
target(name = "broken", driver = "bash", entrypoint = True, deps = [":bad"], run = "echo ran")
target(name = "built", driver = "bash", run = "echo x > $OUT", out = "o.txt")
"#;

struct Ws {
    dir: hcore::fsutil::TempDir,
    /// One `HOME` for every call, as a client's prepare and run share one.
    home: hcore::fsutil::TempDir,
}

fn workspace() -> Ws {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(".hephconfig"), CONFIG).expect("write config");
    std::fs::create_dir_all(dir.path().join("p")).expect("mkdir p");
    std::fs::write(dir.path().join("p/BUILD"), BUILD).expect("write p/BUILD");
    let home = hcore::fsutil::tempdir().expect("home");
    Ws { dir, home }
}

impl Ws {
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_heph"))
            .args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("HEPH_CWD", self.dir.path())
            .env("HEPH_NO_SESSION", "1")
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("HEPH_ADDED_CAS", "off")
            .stdin(Stdio::null())
            .output()
            .expect("run heph")
    }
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

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|e| panic!("canonicalize {}: {e}", p.display()))
}

fn str_at<'a>(v: &'a serde_json::Value, ptr: &str) -> &'a str {
    v.pointer(ptr)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("{ptr} is no string in {v}"))
}

/// The record holds:
/// - the endpoints, sorted by name, with their bound addresses;
/// - the two `source_map` entries in order: `relative` from "", `invocation`
///   from the sandbox, both to the workspace root;
/// - `program`: the staged path of `:bin` inside the sandbox, or null for the
///   endpoint that names none.
///
/// `--prepare` invokes nothing: the tool never prints, and no invocation
/// sandbox is left behind.
#[test]
fn prepare_json() {
    let ws = workspace();
    let args = [
        "run",
        "//p:ep",
        "--endpoint",
        "debug=41234",
        "--invocation",
        "vsc-7f3a",
        "--prepare",
        "--json",
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert!(!stdout(&out).contains("ran"), "the tool ran: {what}");
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {what}"));
    // serde_json's map is sorted.
    let keys: Vec<&str> = v
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        ["addr", "endpoints", "invocation", "sandbox"],
        "{what}"
    );
    assert_eq!(str_at(&v, "/addr"), "//p:ep");
    assert_eq!(str_at(&v, "/invocation"), "vsc-7f3a");
    let sandbox = PathBuf::from(str_at(&v, "/sandbox"));
    assert!(
        sandbox.ends_with("p/__invoke/ep/id-vsc-7f3a/ws"),
        "sandbox {}",
        sandbox.display()
    );
    let root = canon(ws.dir.path());
    let eps = v["endpoints"].as_array().expect("endpoints");
    let names: Vec<&str> = eps.iter().map(|e| str_at(e, "/name")).collect();
    assert_eq!(names, ["aux", "debug"], "{what}");
    for (e, (protocol, address)) in eps.iter().zip([
        ("dap-x", "127.0.0.1:4711"),
        ("gdb-remote", "127.0.0.1:41234"),
    ]) {
        assert_eq!(str_at(e, "/protocol"), protocol);
        assert_eq!(str_at(e, "/address"), address);
        let map = e["source_map"].as_array().expect("source_map");
        assert_eq!(map.len(), 2, "{e}");
        assert_eq!(str_at(e, "/source_map/0/origin"), "relative");
        assert_eq!(str_at(e, "/source_map/0/from"), "");
        assert_eq!(str_at(e, "/source_map/1/origin"), "invocation");
        assert_eq!(Path::new(str_at(e, "/source_map/1/from")), sandbox);
        for i in 0..2 {
            let to = Path::new(str_at(e, &format!("/source_map/{i}/to")));
            assert_eq!(canon(to), root, "{e}");
        }
    }
    assert!(eps[0]["program"].is_null(), "{what}");
    let program = PathBuf::from(str_at(&eps[1], "/program"));
    assert_eq!(program, sandbox.join("p/bin"), "{what}");
    let id_dir = sandbox.parent().expect("id dir");
    assert!(
        !id_dir.exists(),
        "prepare created {}: {what}",
        id_dir.display()
    );

    // `--jq` filters the record.
    let args = [
        "run",
        "//p:ep",
        "--invocation",
        "vsc-7f3a",
        "--prepare",
        "--jq",
        ".endpoints[1].address",
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert_eq!(stdout(&out), "127.0.0.1:2345\n", "{what}");
}

/// Each refusal names its reason and runs nothing: without `--invocation`,
/// with `--copy-out` or `--fields` (exit 2, at parse time); with a
/// selection, an unbound family or a target that is no entrypoint (exit 1).
#[test]
fn prepare_refusals() {
    let ws = workspace();
    let cases: [(&[&str], i32, &[&str]); 6] = [
        (&["run", "//p:ep", "--prepare"], 2, &["--invocation <ID>"]),
        (
            &[
                "run",
                "//p:ep",
                "--invocation",
                "x",
                "--prepare",
                "--copy-out",
                "d",
            ],
            2,
            &["--copy-out"],
        ),
        (
            &[
                "run",
                "//p:ep",
                "--invocation",
                "x",
                "--prepare",
                "--fields",
                "addr",
            ],
            2,
            &["--fields"],
        ),
        (
            &["run", "eps", "//p", "--invocation", "x", "--prepare"],
            1,
            &["is a selection; name one address"],
        ),
        (
            &["run", "//p:fam", "--invocation", "x", "--prepare"],
            1,
            &["//p:fam is a family: param `t` has no value"],
        ),
        (
            &["run", "//p:built", "--invocation", "x", "--prepare"],
            1,
            &[
                "--prepare prepares an entrypoint's run",
                "//p:built",
                "drop --prepare",
            ],
        ),
    ];
    for (args, code, needles) in cases {
        let out = ws.run(args);
        let what = describe(args, &out);
        assert_eq!(out.status.code(), Some(code), "{what}");
        assert!(!stdout(&out).contains("ran"), "the tool ran: {what}");
        assert!(!stdout(&out).contains("sandbox"), "it printed: {what}");
        for n in needles {
            assert!(stderr(&out).contains(n), "{n:?} missing: {what}");
        }
    }
}

/// Without `--json`, stdout holds the `key: value` block and nothing of the
/// build; a build failure is rendered on stderr and exits 1, as `run` does,
/// with nothing on stdout.
#[test]
fn prepare_text_and_exit() {
    let ws = workspace();
    let args = ["run", "//p:ep", "--invocation", "x", "--prepare"];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let text = stdout(&out);
    for line in [
        "addr: //p:ep\n",
        "invocation: x\n",
        "endpoint aux: dap-x 127.0.0.1:4711\n",
        "endpoint debug: gdb-remote 127.0.0.1:2345\n",
    ] {
        assert!(text.contains(line), "{line:?} missing: {what}");
    }
    let sandbox = text
        .lines()
        .find_map(|l| l.strip_prefix("sandbox: "))
        .unwrap_or_else(|| panic!("no sandbox line: {what}"));
    assert!(sandbox.ends_with("id-x/ws"), "{what}");
    assert!(
        text.contains(&format!("endpoint debug program: {sandbox}/p/bin\n")),
        "{what}"
    );
    assert_eq!(text.lines().count(), 6, "only the block on stdout: {what}");

    // With `--json` too: a failed `--prepare` writes no record to stdout.
    let run_args = ["run", "//p:broken"];
    let ran = ws.run(&run_args);
    for json in [false, true] {
        let mut args = vec!["run", "//p:broken", "--invocation", "x", "--prepare"];
        if json {
            args.push("--json");
        }
        let prepared = ws.run(&args);
        let what = format!(
            "{}\n{}",
            describe(&args, &prepared),
            describe(&run_args, &ran)
        );
        assert_eq!(prepared.status.code(), Some(1), "{what}");
        assert_eq!(prepared.status.code(), ran.status.code(), "{what}");
        assert!(stdout(&prepared).is_empty(), "{what}");
        assert!(stderr(&prepared).contains("//p:bad"), "{what}");
    }
}
