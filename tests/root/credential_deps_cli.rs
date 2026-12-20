//! `heph inspect deps` lists the credentials a target names: each is a row,
//! a bare ref in the text output (so the listing pipes into another command)
//! and `origin: "credentials"`, `hashed: false` in `--json`. Of a credential,
//! it lists what the credential's sources reach, and `heph inspect revdeps`
//! follows those edges back. The interactive form's expansion of a credential
//! is tested beside its model, in `src/commands/inspect/deps_explorer.rs`.
//!
//! Drives the built `heph` binary: these are commands, each building its own
//! engine.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: bash\n";

/// `//app:a` depends on `//infra:d` and names the credential `//auth:x`;
/// `//app:gone` names it too, and depends on `//infra:nope`, which does not
/// exist. The credential `//kube:kube` has three sources: an `exec` whose
/// tool is `//kube:kubectl` and which needs `//auth:x`, then the producer
/// `//kube:_kube` (which names `//auth:x` too), then an `exec` that runs
/// under the runner `//kube:devenv`. `//kube:gcp` delegates to
/// `//kube:kube`.
fn workspace() -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), CONFIG).expect("write config");
    for (pkg, build) in [
        (
            "infra",
            "target(name = \"d\", driver = \"bash\", out = \"d.txt\", run = \"echo d > $OUT\")\n",
        ),
        (
            "auth",
            "target(name = \"x\", driver = \"auth.credential\", \
             sources = [heph.auth.env([\"VALUE\"])], \
             present = {\"env\": {\"TOKEN\": \"${value}\"}})\n",
        ),
        (
            "kube",
            "target(name = \"kubectl\", driver = \"bash\", out = \"k.txt\", run = \"true > $OUT\")\n\
             target(name = \"_kube\", driver = \"bash\", cache = False, \
             out = {\"credential\": \"cred.json\"}, credentials = [\"//auth:x\"], \
             run = \"true > $OUT\")\n\
             target(name = \"devenv\", driver = \"bash\", out = \"r.txt\", run = \"true > $OUT\")\n\
             target(name = \"kube\", driver = \"auth.credential\", sources = [\
             heph.auth.exec([\"kubectl-token\"], tools = [\":kubectl\"], \
             credentials = [\"//auth:x\"]), \":_kube\", \
             heph.auth.exec([\"kube-token\"], runner = \":devenv\")], \
             present = {\"env\": {\"TOKEN\": \"${value}\"}})\n\
             target(name = \"gcp\", driver = \"auth.credential\", sources = [\":kube\"], \
             present = {\"env\": {\"TOKEN\": \"${value}\"}})\n",
        ),
        (
            "app",
            "target(name = \"a\", driver = \"bash\", out = \"a.txt\", deps = [\"//infra:d\"], \
             credentials = [\"//auth:x\"], run = \"true > $OUT\")\n\
             target(name = \"gone\", driver = \"bash\", out = \"g.txt\", deps = [\"//infra:nope\"], \
             credentials = [\"//auth:x\"], run = \"true > $OUT\")\n",
        ),
    ] {
        std::fs::create_dir_all(ws.path().join(pkg)).expect("mkdir pkg");
        std::fs::write(ws.path().join(pkg).join("BUILD"), build).expect("write BUILD");
    }
    ws
}

fn run(ws: &Path, args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env_remove("VALUE")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(out: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The credential is a row, its bare ref like any input's, so the listing
/// pipes into another command; `--json` says it is a credential with
/// `origin` and `hashed`. Listing it acquires nothing: `VALUE` is unset, and
/// the command still succeeds.
#[test]
fn inspect_deps_lists_a_credential() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "deps", "//app:a"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "//infra:d\n//auth:x\n",
        "{}",
        describe(&out)
    );

    let out = run(ws.path(), &["inspect", "deps", "--json", "//app:a"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(&out)));
    assert_eq!(
        rows,
        [
            serde_json::json!({"ref": "//infra:d", "missing": null, "origin": "deps", "hashed": true}),
            serde_json::json!({
                "ref": "//auth:x",
                "missing": null,
                "origin": "credentials",
                "hashed": false,
            }),
        ],
        "{}",
        describe(&out)
    );
}

/// A target one of whose deps does not exist still lists its credential
/// beside the missing dep (GRAPH-17), which alone is marked, and the command
/// exits 1.
#[test]
fn inspect_deps_lists_a_credential_beside_a_missing_dep() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "deps", "//app:gone"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", describe(&out));
    assert!(
        lines[0].starts_with("//infra:nope   (missing: "),
        "{}",
        describe(&out)
    );
    assert_eq!(lines[1], "//auth:x", "{}", describe(&out));
}

fn json_rows(out: &Output) -> Vec<serde_json::Value> {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(out)))
}

/// A credential declares no inputs: its deps are what its sources reach,
/// bare refs in the text output, each `--json` row saying through which
/// source and as what. Nothing is acquired: `VALUE` is unset and the
/// command succeeds.
#[test]
fn inspect_deps_of_a_credential_lists_what_its_sources_reach() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "deps", "//kube:kube"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "//auth:x\n//kube:kubectl\n//kube:_kube\n//kube:devenv\n",
        "{}",
        describe(&out)
    );
    let out = run(ws.path(), &["inspect", "deps", "--json", "//kube:kube"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let row = |r: &str, origin: &str, source: u32| {
        serde_json::json!({
            "ref": r, "missing": null, "origin": origin, "hashed": false, "source": source,
        })
    };
    assert_eq!(
        json_rows(&out),
        [
            row("//auth:x", "source_credentials", 1),
            row("//kube:kubectl", "source_tools", 1),
            row("//kube:_kube", "producer", 2),
            row("//kube:devenv", "source_runner", 3),
        ],
        "{}",
        describe(&out)
    );

    let out = run(ws.path(), &["inspect", "deps", "//kube:gcp"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "//kube:kube\n",
        "{}",
        describe(&out)
    );
    let out = run(ws.path(), &["inspect", "deps", "--json", "//kube:gcp"]);
    assert_eq!(
        json_rows(&out),
        [row("//kube:kube", "delegate", 1)],
        "{}",
        describe(&out)
    );
}

/// A source's tool that names no target is listed, marked missing, and the
/// command exits 1, as for a target's own missing dep.
#[test]
fn inspect_deps_of_a_credential_marks_a_missing_tool() {
    let ws = workspace();
    std::fs::create_dir_all(ws.path().join("broken")).expect("mkdir");
    std::fs::write(
        ws.path().join("broken/BUILD"),
        "target(name = \"c\", driver = \"auth.credential\", sources = [\
         heph.auth.exec([\"tok\"], tools = [\":nope\"])], \
         present = {\"env\": {\"TOKEN\": \"${value}\"}})\n",
    )
    .expect("write BUILD");
    let out = run(ws.path(), &["inspect", "deps", "//broken:c"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("//broken:nope   (missing: "),
        "{}",
        describe(&out)
    );
    assert_eq!(stdout.lines().count(), 1, "{}", describe(&out));
}

/// The sorted lines of `heph inspect revdeps <of>`.
fn revdeps(ws: &Path, of: &str) -> Vec<String> {
    let out = run(ws, &["inspect", "revdeps", of]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// The `--json` rows of `heph inspect revdeps <of>`, sorted by address.
fn revdeps_json(ws: &Path, of: &str) -> Vec<serde_json::Value> {
    let out = run(ws, &["inspect", "revdeps", "--json", of]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let mut rows = json_rows(&out);
    rows.sort_by_key(|r| r["addr"].as_str().map(str::to_string));
    rows
}

/// A credential uses what its sources reach: the producer lists it, so does
/// a credential it delegates to, a credential one of its sources needs, a
/// source's tool and its runner. Each line is the bare address, so the
/// listing pipes into another command; `--json`'s `via` says through which
/// source and as what.
#[test]
fn inspect_revdeps_follows_credential_sources() {
    let ws = workspace();
    for (of, origin, source) in [
        ("//kube:_kube", "producer", 2),
        ("//kube:kubectl", "source_tools", 1),
        ("//kube:devenv", "source_runner", 3),
    ] {
        assert_eq!(revdeps(ws.path(), of), ["//kube:kube"], "{of}");
        assert_eq!(
            revdeps_json(ws.path(), of),
            [serde_json::json!({
                "addr": "//kube:kube",
                "via": [{"source": source, "origin": origin}],
            })],
            "{of}"
        );
    }
    assert_eq!(revdeps(ws.path(), "//kube:kube"), ["//kube:gcp"]);
    assert_eq!(
        revdeps_json(ws.path(), "//kube:kube"),
        [serde_json::json!({
            "addr": "//kube:gcp",
            "via": [{"source": 1, "origin": "delegate"}],
        })]
    );
    assert_eq!(
        revdeps(ws.path(), "//auth:x"),
        ["//app:a", "//app:gone", "//kube:_kube", "//kube:kube"]
    );

    assert_eq!(
        revdeps_json(ws.path(), "//auth:x"),
        [
            serde_json::json!({"addr": "//app:a"}),
            serde_json::json!({"addr": "//app:gone"}),
            serde_json::json!({"addr": "//kube:_kube"}),
            serde_json::json!({
                "addr": "//kube:kube",
                "via": [{"source": 1, "origin": "source_credentials"}],
            }),
        ]
    );
}
