//! The "selection incomplete" block at the process boundary, on `heph run`,
//! `heph validate` and their `--json` forms: each skipped package or target
//! is shown as its failure record (message, then `at <location>`), never as
//! the raw error chain under it.
//!
//! The chain is the engine's internals: a `get spec` / `get_def` /
//! `list_packages` / `probing package` frame names a stage of resolution, not
//! anything the user wrote. The block used to print the chain with the frames
//! naming the row's own scope cut out of the text, which left the rest of them
//! in and depended on how each frame was worded.
//!
//! Drives the built `heph` binary: the block is rendered by the command, after
//! the engine has finished, and goes to stderr whatever the output format.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Text that only an error chain carries: a frame naming a stage of
/// resolution, or a memoizer's flattened `{:#}` separator after one.
const FRAMES: &[&str] = &[
    "get spec",
    "get_spec",
    "get def",
    "get_def",
    "list_packages",
    "listing packages",
    "probing package",
    "resolving target",
];

/// The commands under test, text and `--json`. `tree_output_to(//)` selects
/// targets in every package, so the selection resolves each of them.
const CASES: &[&[&str]] = &[
    &["run", "-e", "tree_output_to(//)", "--dangerously-allow-all"],
    &[
        "run",
        "--json",
        "-e",
        "tree_output_to(//)",
        "--dangerously-allow-all",
    ],
    &["validate"],
    &["validate", "--json"],
];

/// What the BUILD file of package `c` fails with when it is evaluated.
const UNDEFINED: &str = "Variable `undefined_one` not found";

/// Writes `files` (path, content) under a fresh workspace with the buildfile
/// and bash plugins.
fn workspace(files: &[(&str, &str)]) -> hcore::fsutil::TempDir {
    let ws = hcore::fsutil::tempdir().expect("tempdir");
    std::fs::write(
        ws.path().join(".hephconfig2"),
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    )
    .expect("write config");
    for (path, content) in files {
        let path = ws.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(&path, content).expect("write BUILD");
    }
    ws
}

/// `//p:ok` resolves; `//a:top` depends on a target no provider defines;
/// `c/BUILD` fails to evaluate; `//d:y` depends on a target of `//c`.
/// Every BUILD file is already formatted, so a `build-format` target the
/// selection runs changes nothing.
fn broken_workspace() -> hcore::fsutil::TempDir {
    workspace(&[
        (
            "p/BUILD",
            "target(\n    name = \"ok\",\n    driver = \"bash\",\n    run = \"true\",\n    labels = [\"x\"],\n)\n",
        ),
        (
            "a/BUILD",
            "target(\n    name = \"top\",\n    driver = \"bash\",\n    run = \"true\",\n    deps = [\"//b:nope\"],\n    labels = [\"x\"],\n)\n",
        ),
        (
            "b/BUILD",
            "target(\n    name = \"x\",\n    driver = \"bash\",\n    run = \"true\",\n)\n",
        ),
        ("c/BUILD", "x = undefined_one\n"),
        (
            "d/BUILD",
            "target(\n    name = \"y\",\n    driver = \"bash\",\n    run = \"true\",\n    deps = [\"//c:z\"],\n)\n",
        ),
    ])
}

fn heph(ws: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home)
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(args: &[&str], out: &Output) -> String {
    format!(
        "heph {args:?}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The block on stderr: from its first line to the end of the stream.
fn block<'a>(args: &[&str], out: &'a Output) -> &'a str {
    let stderr = std::str::from_utf8(&out.stderr).expect("utf-8 stderr");
    stderr
        .find("! selection incomplete")
        .and_then(|at| stderr.get(at..))
        .unwrap_or_else(|| panic!("no incomplete block\n{}", describe(args, out)))
}

/// No stream carries a frame of the chain. On `--json`, stdout is walked as
/// JSON, skipping `boundary`: that field names the stage as a typed value of
/// the documented contract, not as chain text.
fn assert_no_chain(args: &[&str], out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    for frame in FRAMES {
        assert!(
            !stderr.contains(frame),
            "stderr carries the chain frame `{frame}`\n{}",
            describe(args, out)
        );
    }
    if args.contains(&"--json") {
        let json = json_values(args, out);
        let mut strings = Vec::new();
        json.iter().for_each(|v| strings_of(v, &mut strings));
        for s in strings {
            for frame in FRAMES {
                assert!(
                    !s.contains(frame),
                    "stdout carries the chain frame `{frame}` in {s:?}\n{}",
                    describe(args, out)
                );
            }
        }
    } else {
        let stdout = String::from_utf8_lossy(&out.stdout);
        for frame in FRAMES {
            assert!(
                !stdout.contains(frame),
                "stdout carries the chain frame `{frame}`\n{}",
                describe(args, out)
            );
        }
    }
}

/// Stdout as JSON: one document, or, for `heph run --json` on an incomplete
/// selection, the rows of a list left unclosed on purpose (one per line).
fn json_values(args: &[&str], out: &Output) -> Vec<serde_json::Value> {
    if let Ok(v) = serde_json::from_slice(&out.stdout) {
        return vec![v];
    }
    let stdout = std::str::from_utf8(&out.stdout).expect("utf-8 stdout");
    assert!(
        stdout.starts_with('['),
        "stdout is neither JSON nor an unclosed list\n{}",
        describe(args, out)
    );
    stdout
        .lines()
        .skip(1)
        .map(|row| {
            serde_json::from_str(row.strip_suffix(',').unwrap_or(row))
                .unwrap_or_else(|e| panic!("row {row:?} is not JSON: {e}\n{}", describe(args, out)))
        })
        .collect()
}

fn strings_of<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match v {
        serde_json::Value::String(s) => out.push(s),
        serde_json::Value::Array(a) => a.iter().for_each(|v| strings_of(v, out)),
        serde_json::Value::Object(o) => o
            .iter()
            .filter(|(k, _)| k.as_str() != "boundary")
            .for_each(|(_, v)| strings_of(v, out)),
        _ => {}
    }
}

/// Whether `block` has a row for `scope` whose message is `message`, with the
/// next line `at <location>` under it.
fn has_row(block: &str, scope: &str, message: &str, location: &str) -> bool {
    let lines: Vec<&str> = block.lines().collect();
    lines.windows(2).any(|w| {
        w[0].trim_start()
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with(' ') && rest.trim_start().starts_with(message))
            && w[1].trim() == format!("at {location}")
    })
}

/// The box headed `✗ {file}` in `text`: its header and the indented rows
/// under it; the first line that is not indented (a blank line, a status
/// line or the summary) ends it.
fn box_of(text: &str, file: &str) -> Option<String> {
    let from = text.get(text.find(&format!("✗ {file}\n"))?..)?;
    let mut lines = from.split_inclusive('\n');
    Some(
        lines
            .next()
            .into_iter()
            .chain(lines.take_while(|l| l.starts_with("  ")))
            .collect(),
    )
}

/// What `heph run {addr}` draws for `file`, a BUILD file that does not
/// evaluate.
fn run_box(ws: &Path, home: &Path, addr: &str, file: &str) -> String {
    let args: &[&str] = &["run", addr];
    let run = heph(ws, home, args);
    box_of(&String::from_utf8_lossy(&run.stderr), file)
        .unwrap_or_else(|| panic!("run draws a {file} box\n{}", describe(args, &run)))
}

/// A missing target and a BUILD file that fails to evaluate: the package's
/// row and the row of a target that depends into it are the evaluation
/// error's message at its location, and the missing dependency's row is its
/// own message at the `deps` entry.
#[test]
fn a_skipped_target_or_package_shows_its_record_not_its_chain() {
    let ws = broken_workspace();
    let home = hcore::fsutil::tempdir().expect("home");

    for args in CASES {
        let out = heph(ws.path(), home.path(), args);
        assert!(
            !out.status.success(),
            "an incomplete selection fails\n{}",
            describe(args, &out)
        );
        let block = block(args, &out);
        assert!(
            has_row(block, "//c", UNDEFINED, "c/BUILD:1:5"),
            "`//c` is its evaluation error at c/BUILD:1:5\n{}",
            describe(args, &out)
        );
        assert!(
            has_row(block, "//d:y", UNDEFINED, "c/BUILD:1:5"),
            "`//d:y` is its dependency's evaluation error at c/BUILD:1:5\n{}",
            describe(args, &out)
        );
        assert!(
            has_row(
                block,
                "//a:top",
                "//a:top depends on //b:nope, which no provider defines",
                "a/BUILD:5:5"
            ),
            "`//a:top` is its missing dependency at a/BUILD:5:5\n{}",
            describe(args, &out)
        );
        assert_no_chain(args, &out);
    }
}

/// A package listing that fails: the block names the provider and the
/// listing's own error, with no frame of the walk around it.
#[test]
fn a_failed_package_listing_shows_its_record_not_its_chain() {
    use std::os::unix::fs::PermissionsExt as _;

    let ws = workspace(&[
        (
            "p/BUILD",
            "target(\n    name = \"ok\",\n    driver = \"bash\",\n    run = \"true\",\n    labels = [\"x\"],\n)\n",
        ),
        (
            "locked/inner/BUILD",
            "target(\n    name = \"i\",\n    driver = \"bash\",\n    run = \"true\",\n)\n",
        ),
    ]);
    let home = hcore::fsutil::tempdir().expect("home");
    let locked = ws.path().join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
        .expect("lock the directory");
    if std::fs::read_dir(&locked).is_ok() {
        // Running as root: nothing is unreadable, so the listing cannot fail.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
            .expect("unlock the directory");
        eprintln!("skipping: a directory with mode 000 is still readable (root?)");
        return;
    }

    let outs: Vec<(&[&str], Output)> = CASES
        .iter()
        .map(|args| (*args, heph(ws.path(), home.path(), args)))
        .collect();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
        .expect("unlock the directory");

    for (args, out) in &outs {
        assert!(
            !out.status.success(),
            "an incomplete selection fails\n{}",
            describe(args, out)
        );
        let block = block(args, out);
        let row = block
            .lines()
            .find(|l| l.contains("could not list packages"))
            .unwrap_or_else(|| panic!("no listing row\n{}", describe(args, out)));
        assert!(
            row.trim_start()
                .starts_with("provider buildfile could not list packages: ")
                && row.contains("Permission denied"),
            "the row names the provider and the listing's error: {row:?}\n{}",
            describe(args, out)
        );
        assert_no_chain(args, out);
    }
}

/// EVAL-11 (D8, V2): a package whose BUILD file fails to evaluate, which no
/// target leads into. `heph validate` draws the box `heph run //p:a/b` draws
/// for it, less the row saying which requested target led there (validate
/// requests none); `--json` files it under the check whose walk failed on it
/// (`gitignore`: the only walk that must see every package, so the only one
/// that does not skip it) with the record's typed fields; and the package is
/// one skip, counted once, though four walks of validate met it. Before, the
/// box was the error's chain (`error: probing package //p: …`), every typed
/// field was null, and the probe failure counted twice, once as "could not
/// be read" and once as "could not be listed".
#[test]
fn validate_boxes_a_package_that_does_not_evaluate_and_skips_it_once() {
    const BUILD: &str = "target(name = \"a/b\", driver = \"bash\", run = \"echo\")\n";
    let ws = workspace(&[("p/BUILD", BUILD)]);
    let home = hcore::fsutil::tempdir().expect("home");

    let run_box = run_box(ws.path(), home.path(), "//p:a/b", "p/BUILD");

    for args in [&["validate"][..], &["validate", "--json"]] {
        let out = heph(ws.path(), home.path(), args);
        assert!(!out.status.success(), "{}", describe(args, &out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let validate_box = stderr
            .find("✗ p/BUILD\n")
            .and_then(|at| stderr.get(at..))
            .and_then(|from| from.split_once("\nerror: validation failed: 1 problem\n"))
            .map(|(b, _)| b)
            .unwrap_or_else(|| panic!("one p/BUILD box, then the count\n{}", describe(args, &out)));
        assert_eq!(
            run_box,
            format!("{validate_box}  evaluated while looking up //p:a/b, which was requested\n"),
            "{}",
            describe(args, &out)
        );
        let block = block(args, &out);
        assert!(
            block.starts_with("! selection incomplete: 1 skipped while matching `//...`\n"),
            "{}",
            describe(args, &out)
        );
        assert!(
            block.contains("\n  1 package could not be read (provider buildfile)\n")
                && !block.contains("could not be listed (provider"),
            "a package whose probe failed is a probe skip, and no listing skip\n{}",
            describe(args, &out)
        );
        assert_no_chain(args, &out);
    }

    let args: &[&str] = &["validate", "--json"];
    let out = heph(ws.path(), home.path(), args);
    let [doc] = json_values(args, &out)
        .try_into()
        .unwrap_or_else(|_: Vec<_>| panic!("one document\n{}", describe(args, &out)));
    let problems = doc["problems"].as_array().expect("problems");
    let [p] = problems.as_slice() else {
        panic!("one problem\n{}", describe(args, &out));
    };
    assert_eq!(p["check"], "gitignore", "{}", describe(args, &out));
    assert_eq!(
        p["addr"],
        serde_json::Value::Null,
        "{}",
        describe(args, &out)
    );
    assert_eq!(p["file"], "p/BUILD", "{}", describe(args, &out));
    assert_eq!(p["stage"], "eval", "{}", describe(args, &out));
    assert_eq!(
        (
            &p["location"]["file"],
            &p["location"]["line"],
            &p["location"]["col"]
        ),
        (
            &serde_json::json!("p/BUILD"),
            &serde_json::json!(1),
            &serde_json::json!(1)
        ),
        "{}",
        describe(args, &out)
    );
    assert!(
        p["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("target name `a/b` contains `/`")),
        "{}",
        describe(args, &out)
    );
}

/// Two BUILD files that do not evaluate (EVAL-21, V3): `heph validate` draws
/// a box for each, each the box `heph run` draws for that file less the row
/// saying which requested target led there; `--json` has one problem per
/// file with its typed `file`, `stage` and `location`; each package is one
/// skip; and validate exits 1. Before, only the first file was boxed: the
/// `.gitignore` check's walk, which must see every package, stopped at the
/// first one it could not read, and the second was only a skip.
#[test]
fn validate_boxes_every_package_that_does_not_evaluate() {
    const P: &str = "target(name = \"a/b\", driver = \"bash\", run = \"echo\")\n";
    const Q: &str = "target(name = \"t\", driver = \"bash\", run = undefined_q)\n";
    let ws = workspace(&[("p/BUILD", P), ("q/BUILD", Q)]);
    let home = hcore::fsutil::tempdir().expect("home");
    let runs = [
        (
            "p/BUILD",
            "//p:a/b",
            run_box(ws.path(), home.path(), "//p:a/b", "p/BUILD"),
        ),
        (
            "q/BUILD",
            "//q:t",
            run_box(ws.path(), home.path(), "//q:t", "q/BUILD"),
        ),
    ];

    for args in [&["validate"][..], &["validate", "--json"]] {
        let out = heph(ws.path(), home.path(), args);
        assert_eq!(out.status.code(), Some(1), "{}", describe(args, &out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.lines().filter(|l| l.starts_with("✗ ")).count(),
            2,
            "two boxes\n{}",
            describe(args, &out)
        );
        assert!(
            stderr.contains("\nerror: validation failed: 2 problems\n"),
            "{}",
            describe(args, &out)
        );
        for (file, addr, run_box) in &runs {
            let validate_box = box_of(&stderr, file)
                .unwrap_or_else(|| panic!("a {file} box\n{}", describe(args, &out)));
            assert_eq!(
                *run_box,
                format!("{validate_box}  evaluated while looking up {addr}, which was requested\n"),
                "{}",
                describe(args, &out)
            );
        }
        let block = block(args, &out);
        assert!(
            block.starts_with("! selection incomplete: 2 skipped while matching `//...`\n"),
            "{}",
            describe(args, &out)
        );
        assert!(
            block.contains("\n  2 packages could not be read (provider buildfile)\n")
                && !block.contains("could not be listed (provider"),
            "each package is one probe skip\n{}",
            describe(args, &out)
        );
        assert_no_chain(args, &out);
    }

    let args: &[&str] = &["validate", "--json"];
    let out = heph(ws.path(), home.path(), args);
    let [doc] = json_values(args, &out)
        .try_into()
        .unwrap_or_else(|_: Vec<_>| panic!("one document\n{}", describe(args, &out)));
    let problems = doc["problems"].as_array().expect("problems");
    let got: Vec<_> = problems
        .iter()
        .map(|p| {
            (
                p["check"].clone(),
                p["addr"].clone(),
                p["file"].clone(),
                p["stage"].clone(),
                p["location"]["file"].clone(),
                p["location"]["line"].clone(),
                p["location"]["col"].clone(),
            )
        })
        .collect();
    let want = |file: &str, col: u32| {
        (
            serde_json::json!("gitignore"),
            serde_json::Value::Null,
            serde_json::json!(file),
            serde_json::json!("eval"),
            serde_json::json!(file),
            serde_json::json!(1),
            serde_json::json!(col),
        )
    };
    assert_eq!(
        got,
        [want("p/BUILD", 1), want("q/BUILD", 43)],
        "{}",
        describe(args, &out)
    );
}
