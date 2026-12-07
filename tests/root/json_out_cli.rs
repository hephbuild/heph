//! `heph run --json-out PATH` at the process boundary: the document `--json`
//! prints, written to a file instead, with stdout and the display left as
//! they are without it. For a build, the same records `--json` pipes; for an
//! entrypoint, whose program owns stdout, the only JSON form it has: a
//! failing dependency's culprit record, then the entrypoint's own, last.
//!
//! Drives the built `heph` binary: the flag, the file and the exit codes are
//! the command's. The fold itself is `src/commands/run_json.rs`'s.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `ok`, `fails`, `broken` (its dep `:bad` fails) and `slow` are entrypoints;
/// `built` and `bad` are build targets.
const BUILD: &str = r#"
target(name = "bin", driver = "bash", run = "echo bin > $OUT", out = "bin")
target(name = "bad", driver = "bash", run = "echo dep-failed >&2; exit 3", out = "x")
target(name = "built", driver = "bash", run = "echo x > $OUT", out = "o.txt")
target(name = "ok", driver = "bash", entrypoint = True, deps = [":bin"], run = "echo hello-from-ep")
target(name = "fails", driver = "bash", entrypoint = True, run = "echo failing; exit 4")
target(name = "broken", driver = "bash", entrypoint = True, deps = [":bad"], run = "echo ran")
target(name = "slow", driver = "bash", entrypoint = True, run = "echo started; sleep 30")
"#;

struct Ws {
    dir: hcore::fsutil::TempDir,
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
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_heph"));
        cmd.args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("HEPH_CWD", self.dir.path())
            .env("HEPH_NO_SESSION", "1")
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run heph")
    }

    /// A path for a `--json-out` file, outside the workspace.
    fn out(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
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

fn read_json(path: &Path, what: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("reading {}: {e}\n{what}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}\n{what}"))
}

/// The records of a list document, by index.
fn records(v: &serde_json::Value, what: &str) -> Vec<serde_json::Value> {
    v.as_array()
        .unwrap_or_else(|| panic!("not a list: {v}\n{what}"))
        .clone()
}

fn str_of<'a>(v: &'a serde_json::Value, key: &str) -> &'a str {
    v.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("{key} is no string in {v}"))
}

/// A build run's file holds what piped `--json` prints for the same run
/// (`duration_ms` aside), and stdout holds no document; `--fields` shapes
/// the file.
#[test]
fn json_out_build_is_the_json_document() {
    let (piped, filed) = (workspace(), workspace());
    let args = ["run", "//p:built", "--json"];
    let printed = piped.run(&args);
    let what_printed = describe(&args, &printed);
    assert_eq!(printed.status.code(), Some(0), "{what_printed}");

    let path = filed.out("doc.json");
    let path_s = path.to_str().expect("utf-8 path");
    let args = ["run", "//p:built", "--json-out", path_s];
    let out = filed.run(&args);
    let what = format!("{}\n{what_printed}", describe(&args, &out));
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert!(
        !stdout(&out).contains('{') && !stdout(&out).contains('['),
        "a document on stdout: {what}"
    );

    let strip = |v: serde_json::Value| -> Vec<serde_json::Value> {
        records(&v, &what)
            .into_iter()
            .map(|mut r| {
                r.as_object_mut().expect("a record").remove("duration_ms");
                r
            })
            .collect()
    };
    let from_stdout: serde_json::Value =
        serde_json::from_slice(&printed.stdout).unwrap_or_else(|e| panic!("{e}: {what}"));
    let from_file = read_json(&path, &what);
    assert_eq!(strip(from_file), strip(from_stdout), "{what}");

    let fields = filed.out("fields.json");
    let fields_s = fields.to_str().expect("utf-8 path");
    let args = [
        "run",
        "//p:built",
        "--json-out",
        fields_s,
        "--fields",
        "addr,outcome",
    ];
    let out = filed.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let recs = records(&read_json(&fields, &what), &what);
    assert_eq!(recs.len(), 1, "{what}");
    let keys: Vec<&String> = recs[0].as_object().expect("a record").keys().collect();
    assert_eq!(keys, ["addr", "outcome"], "{what}");
}

/// An entrypoint under `--json-out`: its program's stdout stays on stdout
/// (with `--raw` too), the file gets its own record, `ran` with exit 0, or
/// `failed` with the program's exit code and its end as `error`. A failing
/// dependency is a culprit record, `selected: false`, before the
/// entrypoint's `skipped` record naming it.
#[test]
fn json_out_entrypoint_records() {
    let ws = workspace();
    for raw in [false, true] {
        let path = ws.out(&format!("ok-{raw}.json"));
        let mut args = vec!["run", "//p:ok", "--json-out", path.to_str().expect("utf-8")];
        if raw {
            args.push("--raw");
        }
        let out = ws.run(&args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        assert!(stdout(&out).contains("hello-from-ep"), "{what}");
        let recs = records(&read_json(&path, &what), &what);
        assert_eq!(recs.len(), 1, "only the entrypoint's record: {what}");
        let r = &recs[0];
        assert_eq!(str_of(r, "addr"), "//p:ok", "{what}");
        assert_eq!(str_of(r, "outcome"), "ran", "{what}");
        assert_eq!(r["exit_code"], 0, "{what}");
        assert_eq!(r["selected"], true, "{what}");
    }

    let path = ws.out("fails.json");
    let args = [
        "run",
        "//p:fails",
        "--json-out",
        path.to_str().expect("utf-8"),
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    assert!(stdout(&out).contains("failing"), "{what}");
    let recs = records(&read_json(&path, &what), &what);
    assert_eq!(recs.len(), 1, "{what}");
    let r = &recs[0];
    assert_eq!(str_of(r, "addr"), "//p:fails", "{what}");
    assert_eq!(str_of(r, "outcome"), "failed", "{what}");
    assert_eq!(r["exit_code"], 4, "{what}");
    assert_eq!(r["error_is_end"], true, "{what}");
    assert_eq!(str_of(r, "root"), "//p:fails", "{what}");
    assert_eq!(str_of(r, "stage"), "run", "{what}");

    let path = ws.out("broken.json");
    let args = [
        "run",
        "//p:broken",
        "--json-out",
        path.to_str().expect("utf-8"),
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    assert!(!stdout(&out).contains("ran"), "the program ran: {what}");
    let recs = records(&read_json(&path, &what), &what);
    let got: Vec<(&str, &str, bool)> = recs
        .iter()
        .map(|r| {
            (
                str_of(r, "addr"),
                str_of(r, "outcome"),
                r["selected"].as_bool().expect("selected"),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("//p:bad", "failed", false),
            ("//p:broken", "skipped", true)
        ],
        "{what}"
    );
    assert_eq!(str_of(&recs[1], "root"), "//p:bad", "{what}");
}

/// `--json` on an entrypoint is a usage error naming `--json-out`; so is a
/// `--json-out` path that cannot be opened, before anything builds (the
/// failing `:bad` would exit 1).
#[test]
fn json_out_refusals() {
    let ws = workspace();
    let args = ["run", "//p:ok", "--json"];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(2), "{what}");
    assert!(stderr(&out).contains("--json-out"), "{what}");
    assert!(!stdout(&out).contains("hello-from-ep"), "{what}");

    let missing = ws.out("no-such-dir/doc.json");
    let args = [
        "run",
        "//p:bad",
        "--json-out",
        missing.to_str().expect("utf-8"),
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(2), "{what}");
    assert!(stderr(&out).contains("--json-out"), "{what}");
    assert!(!stderr(&out).contains("dep-failed"), "it built: {what}");
    assert!(!missing.exists(), "{what}");
}

/// `--prepare --json-out` prints the text block on stdout, as without it,
/// and writes the `PrepareEntry` record into the file.
#[test]
fn prepare_json_out() {
    let ws = workspace();
    let path = ws.out("prepare.json");
    let args = [
        "run",
        "//p:ok",
        "--invocation",
        "x",
        "--prepare",
        "--json-out",
        path.to_str().expect("utf-8"),
    ];
    let out = ws.run(&args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let text = stdout(&out);
    assert!(text.contains("addr: //p:ok\n"), "{what}");
    assert!(text.contains("invocation: x\n"), "{what}");
    let v = read_json(&path, &what);
    assert_eq!(str_of(&v, "addr"), "//p:ok", "{what}");
    assert_eq!(str_of(&v, "invocation"), "x", "{what}");
    let sandbox = str_of(&v, "sandbox");
    assert!(
        text.contains(&format!("sandbox: {sandbox}\n")),
        "the file and the text disagree: {what}"
    );
}

/// A second run with an `--invocation` ID a live run holds: exit 1, and its
/// file has a `failed` record carrying the `fresh_invocation_id` hint, the
/// kind a client retries on with a fresh ID.
#[test]
fn json_out_invocation_in_use() {
    let ws = workspace();
    let first_args = ["run", "//p:slow", "--invocation", "same"];
    let mut first = ws
        .command(&first_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the first run");
    // Its program prints once it runs: the ID is held from before then.
    let mut line = String::new();
    BufReader::new(first.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("read the first run's stdout");
    assert_eq!(line, "started\n", "the first run did not start its program");

    let path = ws.out("second.json");
    let args = [
        "run",
        "//p:slow",
        "--invocation",
        "same",
        "--json-out",
        path.to_str().expect("utf-8"),
    ];
    let out = ws.run(&args);
    // The first run relays TERM to its program and ends.
    let killed = Command::new("kill")
        .args(["-TERM", &first.id().to_string()])
        .status();
    let ended = first.wait();
    let what = describe(&args, &out);
    assert!(killed.is_ok_and(|s| s.success()), "{what}");
    ended.expect("wait for the first run");

    assert_eq!(out.status.code(), Some(1), "{what}");
    assert!(
        !stdout(&out).contains("started"),
        "the program ran twice: {what}"
    );
    let recs = records(&read_json(&path, &what), &what);
    assert_eq!(recs.len(), 1, "{what}");
    let r = &recs[0];
    assert_eq!(str_of(r, "addr"), "//p:slow", "{what}");
    assert_eq!(str_of(r, "outcome"), "failed", "{what}");
    assert_eq!(str_of(r, "root"), "//p:slow", "{what}");
    let kinds: Vec<&str> = r["hints"]
        .as_array()
        .expect("hints")
        .iter()
        .map(|h| str_of(h, "kind"))
        .collect();
    assert!(kinds.contains(&"fresh_invocation_id"), "{kinds:?}: {what}");
}
