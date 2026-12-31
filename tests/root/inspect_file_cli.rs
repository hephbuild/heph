//! `heph inspect file` at the process boundary: the rows, their shell-safe
//! commands, `:line` selection, the JSON document, `--explain`, each skip
//! reason the CLI can reach, and `heph query`'s opt-in meta fields
//! (`docs/ATTACH.md`).
//!
//! Drives the built `heph` binary: the text and JSON are rendered by the
//! command, after the engine has answered.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use hattach::{MAX_LINE_BYTES, MAX_MATCHES, MAX_SCAN_BYTES};
use hengine::engine::file_targets::MAX_UNKNOWN_GETS;
use serde_json::Value;

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// Targets like those of the Go plugin: a cached package target on every test
/// file, and three entrypoint families bound by a symbol pattern, one with a
/// debug endpoint. Beside them: a fixed line, a glob that matches no test
/// file, an uncached target, and a target with no attach entries.
const BUILD: &str = r#"
TEST = r"^func (Test\w*)\("
target(name = "test", driver = "bash", run = "echo ok > $OUT", out = "o.txt",
    doc = "Test package\n\nEvery test, cached.", attach = ["*_test.go"])
target(name = "run", driver = "bash", entrypoint = True, run = "echo ${param:test}",
    doc = "Run test\n\nOne test.", params = {"test": heph.core.param()},
    attach = [heph.core.attach("*_test.go", pattern = TEST, bind = {"test": "{symbol}"})])
target(name = "file", driver = "bash", entrypoint = True, run = "echo ${param:test}",
    doc = "Run this file's tests", params = {"test": heph.core.param()},
    attach = [heph.core.attach("*_test.go", pattern = TEST, bind = {"test": "{symbols}"})])
target(name = "dbg", driver = "bash", entrypoint = True, run = "echo ${param:test} ${endpoint:debug}",
    doc = "Debug test",
    params = {"test": heph.core.param()},
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)},
    attach = [heph.core.attach("*_test.go", pattern = TEST, bind = {"test": "{symbol}"})])
target(name = "seed", driver = "bash", run = "echo > $OUT", out = "s",
    attach = [heph.core.attach("fixtures.yaml", line = 2)])
target(name = "other", driver = "bash", run = "echo > $OUT", out = "s", attach = ["*.md"])
target(name = "none", driver = "bash", run = "echo > $OUT", out = "s", doc = "Nothing")
target(name = "named", driver = "bash", entrypoint = True, run = "echo ${param:test}",
    params = {"test": heph.core.param()},
    attach = [heph.core.attach("names.txt", pattern = r"^name: (.+)$", bind = {"test": "{symbol}"})])
target(name = "nocache", driver = "bash", run = "echo > $OUT", out = "s", cache = False,
    attach = ["names.txt"])
"#;

/// `TestA` spans lines 3–5 (up to the line before the next match), `TestB`
/// lines 6–8.
const A_TEST: &str =
    "package p\n\nfunc TestA(t *testing.T) {\n}\n\nfunc TestB(t *testing.T) {\n\tx := 1\n}\n";

/// Bound values a shell would read: a `'`, a `$`, spaces, `|` and parens.
const NAMES: &str = "name: it's a $HOME test\nname: a|b (c)\n";

fn workspace() -> hcore::fsutil::TempDir {
    let ws = hcore::fsutil::tempdir().expect("tempdir");
    let root = ws.path();
    write(root, ".hephconfig", CONFIG);
    write(root, "p/BUILD", BUILD);
    write(root, "p/a_test.go", A_TEST);
    write(root, "p/b_test.go", "package p\n");
    write(root, "p/fixtures.yaml", "a: 1\nb: 2\n");
    write(root, "p/names.txt", NAMES);
    write(root, "p/plain.txt", "hi\n");
    write(root, "q/x.txt", "\n");
    ws
}

fn write(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&path, content).unwrap_or_else(|e| panic!("write {rel}: {e}"));
}

/// `heph <args>` run from `cwd`, with `env` set.
fn run_env(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let home = hcore::fsutil::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home.path())
        .env("HEPH_CWD", cwd)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env_remove("HEPH_NO_LISTED_FACTS")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    run_env(cwd, &[], args)
}

fn describe(args: &[&str], out: &Output) -> String {
    format!(
        "heph {args:?}\nexit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `args` run, asserted to exit 0, its stdout parsed as JSON.
fn json(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Value {
    let out = run_env(cwd, env, args);
    let what = describe(args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}\n{what}"))
}

/// The words that a real `sh` reads from `line`. They prove that a printed
/// command, pasted into a shell, gives the argv it stands for.
fn shell_words(line: &str) -> Vec<String> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(format!("for w in {line}; do printf '%s\\0' \"$w\"; done"))
        .env("HOME", "/nonexistent-home")
        .stdin(Stdio::null())
        .output()
        .expect("run sh");
    assert!(out.status.success(), "sh on {line:?}: {out:?}");
    out.stdout
        .split(|b| *b == 0)
        .filter(|w| !w.is_empty())
        .map(|w| String::from_utf8(w.to_vec()).expect("utf-8 word"))
        .collect()
}

/// Each row's `addr`, in the order printed.
fn addrs(doc: &Value) -> Vec<String> {
    doc["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["addr"].as_str().expect("addr").to_owned())
        .collect()
}

/// The text and the JSON have the same rows in the same order. A shell reads
/// each printed command as `heph` + `argv[1..]`. The text has a header only
/// without `:line`, and `:line` keeps the rows whose range holds it. In the
/// JSON every optional field is present, null when unset.
#[test]
fn inspect_file_text_and_json() {
    let ws = workspace();
    let root = ws.path();

    let args = ["inspect", "file", "p/a_test.go"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.first(), Some(&"p/a_test.go — 6 targets"), "{what}");
    assert!(
        text.contains("  file  Test package            heph run --force //p:test\n"),
        "{what}"
    );
    assert!(
        text.contains(r#"heph run '//p:file@test="TestA|TestB"'"#),
        "{what}"
    );
    assert!(
        text.contains(
            "  3     Debug test              heph run //p:dbg@test=TestA    (debug: delve on port 2345)\n"
        ),
        "{what}"
    );

    let doc = json(root, &[], &["inspect", "file", "p/a_test.go", "--json"]);
    assert_eq!(doc["file"], "p/a_test.go");
    assert!(doc["line"].is_null());
    assert!(doc["explain"].is_null());
    assert_eq!(doc["skipped"], serde_json::json!([]));
    assert_eq!(doc["with_entries"], 8);
    assert_eq!(
        addrs(&doc),
        [
            r#"//p:file@test="TestA|TestB""#,
            "//p:test",
            "//p:dbg@test=TestA",
            "//p:run@test=TestA",
            "//p:dbg@test=TestB",
            "//p:run@test=TestB",
        ]
    );
    let rows = doc["rows"].as_array().expect("rows");
    assert_eq!(rows.len() + 1, lines.len(), "a text line per row\n{what}");
    for (row, line) in rows.iter().zip(&lines[1..]) {
        let argv: Vec<&str> = row["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .map(|a| a.as_str().expect("argv word"))
            .collect();
        let cmd = line.split_once("heph ").expect("a command").1;
        let cmd = cmd.split("    (").next().expect("command");
        assert_eq!(shell_words(cmd), argv[1..], "{line}");
        assert_eq!(
            row["cwd"].as_str().map(Path::new).map(Path::exists),
            Some(true)
        );
    }
    // File row: every optional field present, and null.
    let file_row = &rows[1];
    assert_eq!(
        file_row["at"],
        serde_json::json!({"kind": "file", "line": null, "end_line": null, "symbol": null})
    );
    assert_eq!(file_row["endpoints"], serde_json::json!([]));
    // `doc` is the body, the lines after the title.
    assert_eq!(file_row["title"], "Test package");
    assert_eq!(file_row["doc"], "Every test, cached.");
    // A one-line doc is a title with no body: `doc` is null, not "".
    assert_eq!(rows[0]["title"], "Run this file's tests");
    assert!(rows[0]["doc"].is_null(), "{}", rows[0]);
    assert_eq!(
        file_row["target"],
        serde_json::json!({"package": "p", "name": "test", "args": {}})
    );
    // Symbol rows: a 1-based line, an approximate end, the capture.
    assert_eq!(
        rows[2]["at"],
        serde_json::json!({"kind": "symbol", "line": 3, "end_line": 5, "symbol": "TestA"})
    );
    assert_eq!(
        rows[2]["endpoints"],
        serde_json::json!([{"name": "debug", "protocol": "delve", "port": 2345}])
    );
    assert!(rows[2].get("debug").is_none(), "{}", rows[2]);
    assert_eq!(rows[4]["at"]["end_line"], 8);

    // `:line` keeps the rows whose range holds it, and drops the header.
    let args = ["inspect", "file", "p/a_test.go:7"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert!(!stdout(&out).contains("targets"), "{what}");
    let doc = json(root, &[], &["inspect", "file", "p/a_test.go:7", "--json"]);
    assert_eq!(doc["line"], 7);
    assert_eq!(
        addrs(&doc),
        [
            r#"//p:file@test="TestA|TestB""#,
            "//p:test",
            "//p:dbg@test=TestB",
            "//p:run@test=TestB",
        ]
    );

    // A bound value a shell would read (`'`, `$`, spaces, `|`) still pastes.
    let args = ["inspect", "file", "p/names.txt"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let doc = json(root, &[], &["inspect", "file", "p/names.txt", "--json"]);
    let text = stdout(&out);
    for (row, line) in doc["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .zip(text.lines().skip(1))
    {
        let argv: Vec<String> = serde_json::from_value(row["argv"].clone()).expect("argv");
        let cmd = line.split_once("heph ").expect("a command").1;
        assert_eq!(shell_words(cmd), argv[1..], "{line}\n{what}");
    }
    assert!(
        addrs(&doc).contains(&r#"//p:named@test="it's a $HOME test""#.to_owned()),
        "{doc}"
    );

    // Relative to the current package, and absolute; a fixed line's row.
    let pkg = root.join("p");
    let abs = pkg.join("fixtures.yaml");
    for arg in ["fixtures.yaml:2", &format!("{}:2", abs.display())] {
        let args = ["inspect", "file", arg];
        let out = run(&pkg, &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        assert_eq!(
            stdout(&out),
            "  2     seed                    heph run --force //p:seed\n",
            "{what}"
        );
    }
    let doc = json(&pkg, &[], &["inspect", "file", "fixtures.yaml", "--json"]);
    assert_eq!(doc["file"], "p/fixtures.yaml");
    assert_eq!(
        doc["rows"][0]["at"],
        serde_json::json!({"kind": "line", "line": 2, "end_line": null, "symbol": null})
    );

    // No row: exit 0 and the one-line hint; JSON an empty list.
    for (arg, hint) in [
        (
            "p/plain.txt",
            "no targets attached; 8 targets in //p or its parent packages have attach entries, none match this file (--explain)",
        ),
        (
            "p/plain.txt:1",
            "no targets attached at line 1; 8 targets in //p or its parent packages have attach entries (--explain)",
        ),
        (
            "q/x.txt",
            "no targets attached; no target in //q or its parent packages has attach entries",
        ),
    ] {
        let args = ["inspect", "file", arg];
        let out = run(root, &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        assert_eq!(stdout(&out).lines().last(), Some(hint), "{what}");
        let doc = json(root, &[], &["inspect", "file", arg, "--json"]);
        assert_eq!(doc["rows"], serde_json::json!([]), "{arg}");
    }

    // Outside the root, a directory, a missing file: exit 1, and `null`
    // under --json.
    for (arg, error) in [
        ("../x.go", "../x.go: outside the workspace root"),
        ("p", "p: a directory, not a file"),
        ("p/nope.go", "p/nope.go: no such file"),
    ] {
        let args = ["inspect", "file", arg];
        let out = run(root, &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert!(out.stdout.is_empty(), "{what}");
        assert!(stderr(&out).contains(error), "{what}");
        let args = ["inspect", "file", arg, "--json"];
        let out = run(root, &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert_eq!(stdout(&out).trim(), "null", "{what}");
    }

    // `:0` is refused: lines are 1-based.
    let args = ["inspect", "file", "p/a_test.go:0"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    assert!(stderr(&out).contains("lines are 1-based"), "{what}");
}

/// `--explain` names the owners, each candidate's reason and each pattern's
/// count. With entrypoint rows, it also says that their pass is not a CI pass,
/// and names the cached targets attached to the same file. Those are only
/// candidates: nothing links them to the entrypoint.
#[test]
fn inspect_file_explain() {
    let ws = workspace();
    let root = ws.path();

    let args = ["inspect", "file", "p/a_test.go", "--explain"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let text = stdout(&out);
    for line in [
        "explain:",
        "  owners: //p, //",
        "  //p:dbg      attached (2 rows)",
        "  //p:file     attached (1 row)",
        "  //p:other    glob_no_match",
        "  //p:test     attached (1 row)",
        "    2 matches  ^func (Test\\w*)\\(",
        "  5 rows run an entrypoint: in your environment, uncached; a pass there is not a CI pass",
        "  cached targets attached to this file (what CI runs):  heph run --force //p:test",
    ] {
        assert!(text.lines().any(|l| l == line), "`{line}`\n{what}");
    }

    // A pattern entry whose glob matches and whose pattern does not.
    let args = ["inspect", "file", "p/b_test.go", "--explain"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    let text = stdout(&out);
    assert!(
        text.lines()
            .any(|l| l == "  //p:run      pattern_zero_matches"),
        "{what}"
    );
    assert!(
        text.lines()
            .any(|l| l == "    0 matches  ^func (Test\\w*)\\("),
        "{what}"
    );
    // Its only row is the cached one: no entrypoint line.
    assert!(!text.contains("not a CI pass"), "{what}");

    // A package with no attach entries says so.
    let args = ["inspect", "file", "q/x.txt", "--explain"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert!(
        stdout(&out)
            .contains("  owners: //q, //\n  no target in these packages has attach entries\n"),
        "{what}"
    );

    // Without listed facts every target is resolved, so one with no attach
    // entries is a candidate too, and says why it did not attach.
    let doc = json(
        root,
        &[("HEPH_NO_LISTED_FACTS", "1")],
        &["inspect", "file", "p/a_test.go", "--explain", "--json"],
    );
    let reasons: Vec<(String, String, Value)> = doc["explain"]["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .map(|t| {
            (
                t["addr"].as_str().expect("addr").to_owned(),
                t["reason"].as_str().expect("reason").to_owned(),
                t["rows"].clone(),
            )
        })
        .collect();
    for (addr, reason, rows) in [
        ("//p:dbg", "attached", serde_json::json!(2)),
        ("//p:none", "no_attach_entries", Value::Null),
        ("//p:other", "glob_no_match", Value::Null),
        ("//p:test", "attached", serde_json::json!(1)),
    ] {
        assert!(
            reasons.contains(&(addr.to_owned(), reason.to_owned(), rows.clone())),
            "{addr} {reason} {rows}: {reasons:?}"
        );
    }
    assert_eq!(doc["explain"]["owners"], serde_json::json!(["p", ""]));
    assert_eq!(
        doc["explain"]["patterns"],
        serde_json::json!([{"pattern": "^func (Test\\w*)\\(", "matches": 2}])
    );

    // `get_failed` and `facts_unknown_cap` have explain reasons too; their
    // fixtures are in `inspect_file_skipped_reasons`.
}

/// One fixture per skip reason the CLI can reach, each a `skipped (<code>)`
/// line on stderr and a typed entry under `--json`. `pattern_invalid` is
/// not among them: BUILD evaluation refuses a pattern that does not compile,
/// so a buildfile target never reaches the scan with one.
#[test]
fn inspect_file_skipped_reasons() {
    // The scan's skips: one target and one file each.
    let scan = hcore::fsutil::tempdir().expect("tempdir");
    let root = scan.path();
    write(root, ".hephconfig", CONFIG);
    write(
        root,
        "s/BUILD",
        r#"
def t(name, files, pattern, bind = {}):
    target(name = name, driver = "bash", entrypoint = True, run = "echo",
        params = {"x": heph.core.param(default = "d")},
        attach = [heph.core.attach(files, pattern = pattern, bind = bind)])
t("dash", "dash.txt", r"^opt (-\w+)", {"x": "{symbol}"})
t("bin", "bin.dat", r"^(x)")
t("big", "big.txt", r"^(x)")
t("long", "long.txt", r"^(x)")
t("many", "many.txt", r"^(x)")
t("huge", "huge.txt", r"^(\w{20000})")
"#,
    );
    write(root, "s/dash.txt", "opt -v\nopt ok\n");
    write(root, "s/bin.dat", b"x\0y\n");
    write(root, "s/big.txt", vec![b'a'; MAX_SCAN_BYTES + 1]);
    let mut long = b"x\n".to_vec();
    long.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 1));
    long.extend(b"\nx\n");
    write(root, "s/long.txt", long);
    write(root, "s/many.txt", "x\n".repeat(MAX_MATCHES + 1));
    write(root, "s/huge.txt", "x\n");

    // (file, code, the stderr line's text, the JSON fields it sets)
    let cases: [(&str, &str, &str, Value); 6] = [
        (
            "s/dash.txt",
            "value_unaddressable",
            "//s:dash: line 1: the value bound to `x` is not a param value: it starts with `-`",
            serde_json::json!({"addr": "//s:dash", "line": 1, "param": "x"}),
        ),
        (
            "s/bin.dat",
            "binary",
            "a NUL byte near the start: not scanned",
            serde_json::json!({}),
        ),
        (
            "s/big.txt",
            "file_too_large",
            "over the scan limit, so no pattern rows",
            serde_json::json!({}),
        ),
        (
            "s/long.txt",
            "line_too_long",
            "1 line(s) over the line limit, not matched (first: line 2)",
            serde_json::json!({"line": 2}),
        ),
        (
            "s/many.txt",
            "matches_truncated",
            "too many matches: the first 10000 are kept",
            serde_json::json!({}),
        ),
        (
            "s/huge.txt",
            "pattern_too_large",
            r#"//s:huge: pattern "^(\\w{20000})" compiles over its size limit"#,
            serde_json::json!({"addr": "//s:huge", "pattern": "^(\\w{20000})"}),
        ),
    ];
    for (file, code, message, fields) in cases {
        let args = ["inspect", "file", file];
        let out = run(root, &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(0), "{what}");
        let line = format!("skipped ({code}): ");
        let err = stderr(&out);
        let said = err
            .lines()
            .find(|l| l.starts_with(&line))
            .unwrap_or_else(|| panic!("no `{line}`\n{what}"));
        assert!(said.contains(message), "`{message}`\n{what}");
        let doc = json(root, &[], &["inspect", "file", file, "--json"]);
        let skipped = doc["skipped"].as_array().expect("skipped");
        assert_eq!(skipped.len(), 1, "{file}: {doc}");
        assert_eq!(skipped[0]["reason"], code, "{file}: {doc}");
        for (k, v) in fields.as_object().expect("fields") {
            assert_eq!(&skipped[0][k], v, "{file}: {k} in {doc}");
        }
    }
    // The rows the scan kept still print: the matched lines around the long
    // one, and the first MAX_MATCHES of the many.
    let doc = json(root, &[], &["inspect", "file", "s/long.txt", "--json"]);
    assert_eq!(doc["rows"].as_array().map(Vec::len), Some(2), "{doc}");
    let doc = json(root, &[], &["inspect", "file", "s/many.txt", "--json"]);
    assert_eq!(doc["rows"].as_array().map(Vec::len), Some(MAX_MATCHES),);

    // `list_failed`: an owner package that does not evaluate. The file is
    // still answered, with what the other owners attach.
    let list = hcore::fsutil::tempdir().expect("tempdir");
    let root = list.path();
    write(root, ".hephconfig", CONFIG);
    write(
        root,
        "BUILD",
        "target(name = \"top\", driver = \"bash\", run = \"echo > $OUT\", out = \"o\", attach = [\"l/*.txt\"])\n",
    );
    write(root, "l/BUILD", "fail(\"broken on purpose\")\n");
    write(root, "l/f.txt", "\n");
    let args = ["inspect", "file", "l/f.txt"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert!(
        stderr(&out).contains(
            "skipped (list_failed): //l: provider buildfile could not list the package: "
        ),
        "{what}"
    );
    assert!(stderr(&out).contains("broken on purpose"), "{what}");
    assert!(stdout(&out).contains("heph run --force //:top"), "{what}");
    let doc = json(root, &[], &["inspect", "file", "l/f.txt", "--json"]);
    assert_eq!(doc["skipped"][0]["reason"], "list_failed", "{doc}");
    assert_eq!(doc["skipped"][0]["package"], "l", "{doc}");
    assert_eq!(doc["skipped"][0]["provider"], "buildfile", "{doc}");
    assert!(doc["skipped"][0]["addr"].is_null(), "{doc}");

    // A package refused for an invalid attach pattern: its error says the
    // pattern's refusal once, on the text line and in the JSON alike.
    write(
        root,
        "l/BUILD",
        "target(name = \"t\", driver = \"bash\", run = \"echo > $OUT\", out = \"o\",\n    \
         attach = [heph.core.attach(\"f.txt\", pattern = \"(\")])\n",
    );
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let refusal = "attach pattern `(` is not a valid regex";
    assert_eq!(stderr(&out).matches(refusal).count(), 1, "{what}");
    assert_eq!(stderr(&out).matches("unclosed group").count(), 1, "{what}");
    let doc = json(root, &[], &["inspect", "file", "l/f.txt", "--json"]);
    assert_eq!(doc["skipped"][0]["reason"], "list_failed", "{doc}");
    let error = doc["skipped"][0]["error"].as_str().expect("error");
    assert_eq!(error.matches(refusal).count(), 1, "{doc}");

    // `get_failed`: a listed target whose spec is refused (a param in an
    // option of a driver that does not exist).
    // `facts_unknown_cap`: without listed facts, past the cap of targets
    // resolved to learn their attach entries.
    let get = hcore::fsutil::tempdir().expect("tempdir");
    let root = get.path();
    write(root, ".hephconfig", CONFIG);
    let n = MAX_UNKNOWN_GETS + 10;
    write(
        root,
        "g/BUILD",
        format!(
            "target(name = \"nod\", driver = \"nope\", opt = \"${{param:x}}\",\n    \
             params = {{\"x\": heph.core.param(default = \"d\")}}, attach = [\"f.txt\"])\n\
             [target(name = \"t%d\" % i, driver = \"bash\", run = \"echo > $OUT\", out = \"o\",\n    \
             attach = [\"f.txt\"]) for i in range({n})]\n"
        ),
    );
    write(root, "g/f.txt", "\n");
    let args = ["inspect", "file", "g/f.txt"];
    let out = run(root, &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let err = stderr(&out);
    // The unknown driver is reported before the param reference it would
    // refuse.
    assert!(
        err.contains("skipped (get_failed): //g:nod: driver not found: nope"),
        "{what}"
    );
    // The refusal names the target itself: the line says it once.
    let line = err
        .lines()
        .find(|l| l.contains("skipped (get_failed)"))
        .expect("get_failed line");
    assert_eq!(line.matches("//g:nod").count(), 1, "{what}");
    assert_eq!(
        stdout(&out).lines().count(),
        n + 1,
        "every t<i> row\n{what}"
    );

    let doc = json(
        root,
        &[("HEPH_NO_LISTED_FACTS", "1")],
        &["inspect", "file", "g/f.txt", "--json", "--explain"],
    );
    let skipped = doc["skipped"].as_array().expect("skipped");
    let codes: BTreeSet<&str> = skipped
        .iter()
        .map(|s| s["reason"].as_str().expect("reason"))
        .collect();
    assert_eq!(
        codes,
        BTreeSet::from(["facts_unknown_cap", "get_failed"]),
        "{doc}"
    );
    let capped = skipped
        .iter()
        .filter(|s| s["reason"] == "facts_unknown_cap")
        .count();
    // Every listed target is a candidate (the n + 1 declared and the
    // package's BUILD checks); the first MAX_UNKNOWN_GETS are resolved.
    let candidates = doc["explain"]["targets"].as_array().expect("targets");
    assert!(candidates.len() > n, "{doc}");
    assert_eq!(capped, candidates.len() - MAX_UNKNOWN_GETS, "{doc}");
    let explained: BTreeSet<&str> = candidates
        .iter()
        .map(|t| t["reason"].as_str().expect("reason"))
        .collect();
    assert!(explained.contains("get_failed"), "{doc}");
    assert!(explained.contains("facts_unknown_cap"), "{doc}");
}

/// An entrypoint row runs in the caller's environment and uncached, so it
/// says so (`entrypoint: true, cached: false`) and its argv has no
/// `--force`; a cacheable target's row carries `--force`; an uncached
/// non-entrypoint is neither.
#[test]
fn inspect_file_rows_mark_entrypoints() {
    let ws = workspace();
    let root = ws.path();
    for file in ["p/a_test.go", "p/names.txt"] {
        let doc = json(root, &[], &["inspect", "file", file, "--json"]);
        for row in doc["rows"].as_array().expect("rows") {
            let name = row["target"]["name"].as_str().expect("name");
            let argv: Vec<&str> = row["argv"]
                .as_array()
                .expect("argv")
                .iter()
                .map(|a| a.as_str().expect("word"))
                .collect();
            let (entrypoint, cached) = match name {
                "run" | "file" | "dbg" | "named" => (true, false),
                "test" => (false, true),
                "nocache" => (false, false),
                other => panic!("unexpected row {other}: {doc}"),
            };
            assert_eq!(row["entrypoint"], entrypoint, "{row}");
            assert_eq!(row["cached"], cached, "{row}");
            assert_eq!(argv.get(1), Some(&"run"), "{row}");
            assert_eq!(argv.contains(&"--force"), cached, "{row}");
            assert_eq!(argv.last(), row["addr"].as_str().as_ref(), "{row}");
        }
    }
}

/// `doc`, `params`, `attach` and `endpoints` are opt-in `query` fields: absent
/// from the default document, typed when named, null or empty when the
/// target declares none.
#[test]
fn query_fields_doc_params_attach_endpoints() {
    let ws = workspace();
    let root = ws.path();
    let doc = json(
        root,
        &[],
        &[
            "query",
            "--fields",
            "addr,doc,params,attach,endpoints",
            "-e",
            "//p:dbg || //p:seed || //p:none",
        ],
    );
    let by_addr = |addr: &str| {
        doc.as_array()
            .expect("list")
            .iter()
            .find(|r| r["addr"] == addr)
            .unwrap_or_else(|| panic!("{addr} in {doc}"))
            .clone()
    };
    assert_eq!(
        by_addr("//p:dbg"),
        serde_json::json!({
            "addr": "//p:dbg",
            "doc": {"title": "Debug test", "body": ""},
            "params": {"test": {"default": null}},
            "attach": [{"files": ["*_test.go"], "line": null,
                        "pattern": "^func (Test\\w*)\\(", "bind": {"test": "{symbol}"}}],
            "endpoints": [{"name": "debug", "protocol": "delve", "port": 2345}],
        })
    );
    assert_eq!(
        by_addr("//p:seed"),
        serde_json::json!({
            "addr": "//p:seed", "doc": null, "params": {},
            "attach": [{"files": ["fixtures.yaml"], "line": 2, "pattern": null, "bind": {}}],
            "endpoints": [],
        })
    );
    assert_eq!(
        by_addr("//p:none"),
        serde_json::json!({
            "addr": "//p:none", "doc": {"title": "Nothing", "body": ""}, "params": {},
            "attach": [], "endpoints": [],
        })
    );

    let doc = json(root, &[], &["query", "--json", "//p:dbg"]);
    for field in ["doc", "params", "attach", "endpoints"] {
        assert!(doc[0].get(field).is_none(), "{field} by default: {doc}");
    }
}
