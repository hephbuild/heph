//! A family at the process boundary: the reads that need a def (`inspect
//! deps`, `inspect def`, `inspect hashin`) refuse an address that leaves a
//! required param unbound with the `FamilyUnbound` diagnostic and its bind
//! hint, never the raw error chain under it. The hint binds the way the
//! command can: `heph run` of the family with `--param`, every other reader
//! in the address.
//!
//! Drives the built `heph` binary: the diagnostic is rendered by the command,
//! after the engine has finished.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `fam` is a family: `test` is required and has no default. `dflt` is not:
/// its `test` has a default. `user` depends on `fam` unbound. Only `fam`
/// carries the label `ide`.
const BUILD: &str = r#"
target(name = "fam", driver = "bash", run = "echo ${param:test} > $OUT", out = "f.txt",
    doc = "Run test\n\nOne test, by name.",
    params = {"test": heph.core.param()}, attach = ["a_test.go"], labels = ["ide"])
target(name = "dflt", driver = "bash", run = "echo ${param:test} > $OUT", out = "f.txt",
    params = {"test": heph.core.param(default = "x")})
target(name = "user", driver = "bash", run = "cat $SRC > $OUT", deps = [":fam"], out = "u.txt")
"#;

/// The bind hint in the address form: what `inspect` and a dependent's
/// `deps` can write.
const ADDRESS_FORM: &str = "give it one: //p:fam@test=<value>";
/// The bind hint in `heph run`'s form, for the address the run requested.
const RUN_PARAM_FORM: &str = "give it one: heph run --param test=<value> //p:fam";
/// Where the values come from, root-relative.
const VALUES_FROM: &str =
    "its values come from p/a_test.go (heph inspect file p/a_test.go lists them)";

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
        // `inspect` takes no `--param`: the hint binds in the address.
        assert!(stderr.contains(ADDRESS_FORM), "{what}");
        assert!(!stderr.contains("--param"), "{what}");
        assert!(stderr.contains(VALUES_FROM), "{what}");
        for frame in FRAMES {
            assert!(!stderr.contains(frame), "chain frame `{frame}`\n{what}");
        }
    }
}

/// `heph run` of the family itself is told to bind with `--param`; `heph run`
/// of a dependent is told the address form, which is what its `deps` can
/// write (board r1 product-vision 2).
#[test]
fn run_binds_the_requested_family_with_param_and_a_dependent_in_the_address() {
    let ws = workspace();
    let cases: [(&str, &str, &str); 2] = [
        ("//p:fam", RUN_PARAM_FORM, ADDRESS_FORM),
        ("//p:user", ADDRESS_FORM, RUN_PARAM_FORM),
    ];
    for (addr, want, not) in cases {
        let args = ["run", addr];
        let out = run(ws.path(), &args);
        let what = describe(&args, &out);
        assert_eq!(out.status.code(), Some(1), "{what}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(want), "{what}");
        assert!(!stderr.contains(not), "{what}");
        assert!(stderr.contains(VALUES_FROM), "{what}");
    }
}

/// An address its params refuse (`ParamError`: an undeclared arg, a value
/// that is not a param value) prints the refusal's diagnostic and its hint,
/// from a read and from `heph run` alike, and exits 1 with no chain frame.
/// A hint that binds params binds them the way the command can: `inspect`
/// in the address, `heph run` with `--param` (board r1 product-vision 2).
#[test]
fn a_refused_param_prints_its_diagnostic() {
    let ws = workspace();
    // Each address, the headline it gets, and the hint under it from
    // `inspect` and from `heph run`.
    let cases: [(&str, &str, &str, &str); 3] = [
        (
            "//p:dflt@goos=linux",
            "//p:dflt@goos=linux: `goos` is not a param of this target; it declares `test`",
            // `test` has a default, so the hint binds nothing.
            "address it as: //p:dflt\n",
            "run it with: heph run //p:dflt\n",
        ),
        (
            "//p:fam@goos=linux",
            "//p:fam@goos=linux: `goos` is not a param of this target; it declares `test`",
            "address it as: //p:fam@test=<value>\n",
            "run it with: heph run --param test=<value> //p:fam\n",
        ),
        (
            "//p:dflt@test=-x",
            "param `test`: `-x` is not a param value: it starts with `-`",
            "no `${`, and no leading `-`",
            "no `${`, and no leading `-`",
        ),
    ];
    for (addr, headline, inspect_hint, run_hint) in cases {
        for verb in [&["inspect", "spec"][..], &["inspect", "def"], &["run"]] {
            let hint = if verb == ["run"] {
                run_hint
            } else {
                assert!(!inspect_hint.contains("--param"));
                inspect_hint
            };
            let args: Vec<&str> = verb.iter().copied().chain([addr]).collect();
            let out = run(ws.path(), &args);
            let what = describe(&args, &out);
            assert_eq!(out.status.code(), Some(1), "{what}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(headline), "{what}");
            assert!(stderr.contains(hint), "{what}");
            // Said once: the value rule is not repeated by the chain under it.
            assert_eq!(
                stderr.matches("is not a param value").count(),
                usize::from(addr.ends_with("-x")),
                "{what}"
            );
            for frame in FRAMES {
                assert!(!stderr.contains(frame), "chain frame `{frame}`\n{what}");
            }
        }
    }
}

/// A selection whose every match is a family runs nothing, and says so: the
/// matches were families, and how to run one, with its missing param named.
#[test]
fn a_selection_of_only_families_says_how_to_run_one() {
    let ws = workspace();
    let args = ["run", "ide", "//p/..."];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("the 1 target the selection matched is a family"),
        "{what}"
    );
    assert!(
        stderr.contains("heph run --param test=<value> //p:fam"),
        "{what}"
    );
    assert!(!stderr.contains("Check the selector"), "{what}");
}

/// `inspect spec` prints the meta beside the spec, in `query --json`'s shape
/// for the same fields, and a family's spec with its params unbound; `spec`
/// itself, what a driver sees, carries none of it (I1).
#[test]
fn inspect_spec_prints_meta() {
    let ws = workspace();
    let args = ["inspect", "spec", "//p:fam"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect(&what);
    assert_eq!(
        doc["doc"],
        serde_json::json!({"title": "Run test", "body": "One test, by name."}),
        "{what}"
    );
    assert_eq!(
        doc["params"],
        serde_json::json!({"test": {"default": null}}),
        "{what}"
    );
    assert_eq!(
        doc["attach"][0]["files"],
        serde_json::json!(["a_test.go"]),
        "{what}"
    );
    assert_eq!(doc["debug"], serde_json::Value::Null, "{what}");
    assert_eq!(doc["provider"], "buildfile", "{what}");
    assert_eq!(doc["spec"]["driver"], "bash", "{what}");
    let spec = doc["spec"].to_string();
    for key in ["\"doc\"", "\"params\"", "\"attach\""] {
        assert!(!spec.contains(key), "{key} in the spec\n{what}");
    }

    // A target with no meta: the fields are there, empty.
    let args = ["inspect", "spec", "//p:dflt"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect(&what);
    assert_eq!(doc["doc"], serde_json::Value::Null, "{what}");
    assert_eq!(doc["attach"], serde_json::json!([]), "{what}");
    assert_eq!(
        doc["params"],
        serde_json::json!({"test": {"default": "x"}}),
        "{what}"
    );
}

/// The one `heph run --json` entry for `addr` in `out`'s array.
fn run_entry(out: &Output, addr: &str, what: &str) -> serde_json::Value {
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect(what);
    doc.as_array()
        .expect(what)
        .iter()
        .find(|e| e["addr"] == addr)
        .cloned()
        .unwrap_or_else(|| panic!("no entry for {addr}\n{what}"))
}

/// `heph run --json` of a family left unbound: exit 1, its entry failed with
/// the typed `family_unbound` object naming the missing param and the attach
/// entries its values come from. Bound, it builds and the object is null.
#[test]
fn run_json_on_a_family_carries_family_unbound() {
    let ws = workspace();
    let args = ["run", "--json", "//p:fam"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    let entry = run_entry(&out, "//p:fam", &what);
    assert_eq!(entry["outcome"], "failed", "{what}");
    assert_eq!(
        entry["family_unbound"],
        serde_json::json!({"missing": ["test"], "attach": ["p/a_test.go"]}),
        "{what}"
    );

    let args = ["run", "--json", "//p:fam@test=TestA"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let entry = run_entry(&out, "//p:fam@test=TestA", &what);
    assert_ne!(entry["outcome"], "failed", "{what}");
    assert_eq!(entry["family_unbound"], serde_json::Value::Null, "{what}");
}

/// `--param` on a target that declares no params still runs the address it
/// forms (I3: args pass through a param-less target), but says so: the key
/// binds no param, so a typo'd target or a forgotten `params` would otherwise
/// pass unnoticed (board r1 product-vision 7, feature-quality 9). A target
/// that declares the param gets no warning.
#[test]
fn param_on_a_target_without_params_warns() {
    let ws = workspace();
    std::fs::write(
        ws.path().join("p/BUILD"),
        format!(
            "{BUILD}\ntarget(name = \"plain\", driver = \"bash\", run = \"echo hi > $OUT\", \
             out = \"o.txt\")\n"
        ),
    )
    .expect("write p/BUILD");
    let warning = "declares no params";

    let args = ["run", "--param", "test=X", "//p:plain"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(warning), "{what}");
    assert!(stderr.contains("//p:plain@test=X"), "{what}");

    let args = ["run", "--param", "test=X", "//p:dflt"];
    let out = run(ws.path(), &args);
    let what = describe(&args, &out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(warning),
        "{what}"
    );
}
