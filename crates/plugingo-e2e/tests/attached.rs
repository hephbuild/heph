#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! What plugin-go attaches to a package's tests, end to end (spec example 1):
//! the `doc` and file list on the cached `test` / `xtest`, the three
//! entrypoint families per test binary, what running one does, and the
//! generated testmain's no-match exit (D16) that keeps a stale button from
//! reading as a pass.
//!
//! An entrypoint runs on the caller's own fds, so the fixture's tests record
//! what ran to a file in the directory `$HEPH_TEST_OUT` names
//! (`testdata/attached`).

mod common;

use anyhow::Context as _;
use common::{fixture, make_workspace, require_go};
use futures::TryStreamExt as _;
use hcore::htvalue::Value;
use hcore::process::Exit;
use heph::engine::listed::ListedFactMismatch;
use heph::engine::spec::EngineTargetSpec;
use heph::engine::{Discovery, InvokeOutcome, InvokeRequest};
use heph::htaddr::Addr;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use hplugin::provider::{EntryKind, TargetMeta};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The entrypoint families plugin-go declares beside a package's tests.
const FAMILIES: [&str; 6] = [
    "test_run",
    "test_file",
    "test_debug",
    "xtest_run",
    "xtest_file",
    "xtest_debug",
];

/// The pattern every family's attach entry carries, spelled again here so a
/// change to plugin-go's is a visible change to this test.
const GO_TEST: &str = r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)";

/// The caller's variable naming the directory the fixture records into.
const TEST_OUT: &str = "HEPH_TEST_OUT";

/// `//<pkg>:<name>@<args>`, built rather than parsed so a value needs no
/// quoting.
fn addr(pkg: &str, name: &str, args: &[(&str, &str)]) -> Addr {
    Addr::new(
        PkgBuf::from(pkg),
        name.to_string(),
        args.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    )
}

/// `//<pkg>:<name>@v=host`.
fn host(pkg: &str, name: &str) -> Addr {
    addr(pkg, name, &[("v", "host")])
}

/// The cached runner of a family's test binary: what CI runs.
fn runner_of(family: &str) -> &'static str {
    if family.starts_with("xtest") {
        "xtest"
    } else {
        "test"
    }
}

/// Every addr a whole-workspace walk lists, unresolved.
async fn listed(ws: &htestkit::Workspace) -> anyhow::Result<Vec<Addr>> {
    ws.engine
        .clone()
        .query(
            ws.engine.new_state(),
            &Matcher::PackagePrefix(PkgBuf::from("")),
            Discovery::Complete,
        )
        .try_collect()
        .await
}

/// The family names listed in `pkg`.
fn families_in(addrs: &[Addr], pkg: &str) -> BTreeSet<String> {
    addrs
        .iter()
        .filter(|a| a.package.as_str() == pkg && FAMILIES.contains(&a.name.as_str()))
        .map(|a| a.name.clone())
        .collect()
}

/// The spec `addr` resolves to, or `None` when no provider declares it.
async fn resolve(
    ws: &htestkit::Workspace,
    addr: &Addr,
) -> anyhow::Result<Option<Arc<EngineTargetSpec>>> {
    let spec = ws
        .engine
        .clone()
        .get_spec(ws.engine.new_state(), addr)
        .await;
    heph::engine::query::skip_unresolvable(addr, spec)
}

async fn must_resolve(
    ws: &htestkit::Workspace,
    addr: &Addr,
) -> anyhow::Result<Arc<EngineTargetSpec>> {
    resolve(ws, addr)
        .await?
        .with_context(|| format!("{addr} does not resolve"))
}

fn meta(spec: &EngineTargetSpec) -> &TargetMeta {
    spec.meta
        .as_deref()
        .unwrap_or_else(|| panic!("{}: no meta", spec.addr))
}

/// A map-of-strings config value, sorted; empty when absent.
fn string_map(v: Option<&Value>) -> BTreeMap<String, String> {
    match v {
        Some(Value::Map(m)) => m
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => (k.clone(), s.clone()),
                other => panic!("{k}: not a string: {other:?}"),
            })
            .collect(),
        None => BTreeMap::new(),
        Some(other) => panic!("not a map: {other:?}"),
    }
}

/// The attach entry's files, as declared.
fn files(meta: &TargetMeta) -> Vec<Vec<String>> {
    meta.attach
        .iter()
        .map(|e| e.files().iter().map(|g| g.as_str().to_owned()).collect())
        .collect()
}

/// Run the entrypoint `addr` as `heph run <addr>` from the workspace root,
/// with a caller environment of `PATH` and `env`.
async fn invoke(
    ws: &htestkit::Workspace,
    addr: Addr,
    env: &[(&str, &Path)],
) -> anyhow::Result<Exit> {
    let mut caller: Vec<(OsString, OsString)> = vec![("PATH".into(), "/usr/bin:/bin".into())];
    caller.extend(
        env.iter()
            .map(|(k, v)| (OsString::from(k), v.as_os_str().to_owned())),
    );
    let shown = addr.format();
    let req = InvokeRequest::new(addr, ws.dir.path(), caller);
    match Arc::clone(&ws.engine)
        .invoke(ws.engine.new_state(), req)
        .await
        .with_context(|| format!("invoking {shown}"))?
    {
        InvokeOutcome::Exited(exit) => Ok(exit),
        InvokeOutcome::Failed(e) => Err(e.context(format!("invoking {shown}"))),
        other => anyhow::bail!("invoking {shown}: unexpected outcome {other:?}"),
    }
}

/// The tests that recorded themselves under `out`, sorted.
fn ran(out: &Path) -> Vec<String> {
    let mut ran: Vec<String> = std::fs::read_to_string(out.join("ran"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    ran.sort();
    ran
}

/// A fresh, empty directory `name` under `tmp`.
fn out_dir(tmp: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let dir = tmp.join(name);
    std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

// Example 1, "What plugin-go declares": the cached runners gain a doc and
// their binary's test files; each binary gets three families that copy its
// runner's deps and env but the pass lists (E3); a package under a runner
// gets none; a user target of a family's name wins.
#[tokio::test]
async fn plugin_go_declares_use_cases() -> anyhow::Result<()> {
    require_go!();
    // `//pre`'s tests run under a runner. Nothing here runs it, so it need not
    // exist.
    let dir = fixture("attached")?;
    std::fs::write(
        dir.path().join("pre").join("BUILD"),
        r#"provider_state(provider = "go", test = {"runner": "//:runner"})"#,
    )?;
    let ws = make_workspace(dir)?;

    let addrs = listed(&ws).await?;
    let all: BTreeSet<String> = FAMILIES.iter().map(|f| (*f).to_string()).collect();
    assert_eq!(families_in(&addrs, "two"), all, "{addrs:?}");
    assert_eq!(families_in(&addrs, "pre"), BTreeSet::new(), "{addrs:?}");

    // `test` / `xtest`: a doc and one plain entry over the binary's files.
    for (name, file) in [("test", "two_test.go"), ("xtest", "two_x_test.go")] {
        let spec = must_resolve(&ws, &host("two", name)).await?;
        let meta = meta(&spec);
        let doc = meta.doc.as_ref().expect("a doc");
        assert_eq!(&**doc.title(), "Test package", "{name}");
        assert!(
            doc.body().contains("This is what CI runs"),
            "{name}: {doc:?}"
        );
        assert!(!meta.is_family(), "{name}");
        assert!(meta.params.is_empty() && meta.debug.is_none(), "{name}");
        assert_eq!(files(meta), [[file]], "{name}");
        assert!(
            matches!(meta.attach[0].kind(), EntryKind::File),
            "{name}: {:?}",
            meta.attach[0]
        );
    }

    for family in FAMILIES {
        let ci = must_resolve(&ws, &host("two", runner_of(family))).await?;
        // Not vacuous: `:test` has what the entrypoints must drop.
        assert!(ci.config.contains_key("pass_env"), "{:?}", ci.config);
        assert!(
            ci.config.contains_key("runtime_pass_env"),
            "{:?}",
            ci.config
        );
        let mut want_env = string_map(ci.config.get("env"));
        want_env.extend(string_map(ci.config.get("runtime_env")));
        assert_eq!(
            want_env,
            BTreeMap::from([
                ("FROM_ENV".to_string(), "env".to_string()),
                ("FROM_RUNTIME_ENV".to_string(), "runtime_env".to_string()),
            ]),
            "the fixture's test state"
        );

        // The bare family: what a listing names, and what an editor reads.
        let spec = must_resolve(&ws, &host("two", family)).await?;
        assert_eq!(spec.provider, "go", "{family}");
        assert_eq!(spec.labels, ["ide"], "{family}");
        assert_eq!(spec.driver, ci.driver, "{family}");
        assert_eq!(
            spec.config.get("entrypoint"),
            Some(&Value::Bool(true)),
            "{family}"
        );
        assert_eq!(spec.config.get("deps"), ci.config.get("deps"), "{family}");
        assert_eq!(
            string_map(spec.config.get("env")),
            want_env,
            "{family}: env"
        );
        for dropped in [
            "pass_env",
            "runtime_pass_env",
            "runtime_env",
            "runner",
            "out",
        ] {
            assert!(
                !spec.config.contains_key(dropped),
                "{family} carries {dropped}"
            );
        }

        let meta = meta(&spec);
        assert!(meta.is_family(), "{family}");
        let test = meta
            .params
            .get("test")
            .unwrap_or_else(|| panic!("{family}: no test param"));
        assert!(test.is_required(), "{family}");
        let doc = meta.doc.as_ref().expect("a doc");
        let (title, bind) = match family.rsplit('_').next() {
            Some("run") => ("Run test", "{symbol}"),
            Some("file") => ("Run this file's tests", "{symbols}"),
            Some("debug") => ("Debug test", "{symbol}"),
            other => panic!("{family}: {other:?}"),
        };
        assert_eq!(&**doc.title(), title, "{family}");
        let ci_line = format!(
            "Runs in your environment, uncached; CI runs `:{}`.",
            runner_of(family)
        );
        assert!(doc.body().ends_with(&ci_line), "{family}: {doc:?}");
        if family.ends_with("_debug") {
            let port = meta.params.get("port").expect("a port param");
            assert_eq!(port.default.as_ref().map(|v| v.as_str()), Some("2345"));
            let debug = meta.debug.as_ref().expect("debug");
            assert_eq!(&*debug.protocol, "delve");
            assert_eq!(debug.port.as_str(), "port");
            assert_eq!(meta.params.len(), 2, "{family}");
        } else {
            assert!(meta.debug.is_none(), "{family}");
            assert_eq!(meta.params.len(), 1, "{family}");
        }
        let file = if family.starts_with("xtest") {
            "two_x_test.go"
        } else {
            "two_test.go"
        };
        assert_eq!(files(meta), [[file]], "{family}");
        let entry = &meta.attach[0];
        let EntryKind::Pattern(pattern) = entry.kind() else {
            panic!("{family}: {entry:?}");
        };
        assert_eq!(&**pattern.source(), GO_TEST, "{family}");
        let binds: Vec<(&str, &str)> = entry
            .bind()
            .iter()
            .map(|(k, t)| (&**k, &**t.source()))
            .collect();
        assert_eq!(binds, [("test", bind)], "{family}");
    }

    // Under a runner: the cached runner keeps its doc and files, and no
    // family resolves (example 8).
    let test = must_resolve(&ws, &host("pre", "test")).await?;
    assert_eq!(
        test.config.get("runner"),
        Some(&Value::String("//:runner".into()))
    );
    assert_eq!(files(meta(&test)), [["pre_test.go"]]);
    for family in ["test_run", "test_file", "test_debug"] {
        assert!(
            resolve(&ws, &host("pre", family)).await?.is_none(),
            "{family} under a runner"
        );
    }

    // A user target of a family's name wins: the buildfile provider is asked
    // first and answers the name under any args, so every listed `test_run`
    // is the user's. `heph validate` reports go's listing of it (D13); the
    // other families stay plugin-go's.
    let dir = fixture("attached")?;
    let build = dir.path().join("two").join("BUILD");
    let mut content = std::fs::read_to_string(&build)?;
    content.push_str(
        "\ntarget(name = \"test_run\", driver = \"bash\", run = \"printf mine > $OUT\", out = \"mine.txt\")\n",
    );
    std::fs::write(&build, content)?;
    let ws = make_workspace(dir)?;
    let addrs = listed(&ws).await?;
    let mut user = Vec::new();
    for a in addrs
        .iter()
        .filter(|a| a.package.as_str() == "two" && a.name == "test_run")
    {
        let spec = must_resolve(&ws, a).await?;
        user.push((a.format(), spec.provider.clone()));
    }
    assert!(
        user.iter().any(|(a, _)| a == "//two:test_run"),
        "the user's target is listed: {user:?}"
    );
    assert!(
        user.iter().any(|(a, _)| a != "//two:test_run"),
        "go lists its test_run too: {user:?}"
    );
    assert!(
        user.iter().all(|(_, p)| p == "buildfile"),
        "plugin-go answered beside the user's test_run: {user:?}"
    );
    for family in ["test_file", "test_debug", "xtest_run"] {
        let spec = must_resolve(&ws, &host("two", family)).await?;
        assert_eq!(spec.provider, "go", "{family}");
    }
    let mismatches = ws
        .engine
        .clone()
        .listed_fact_mismatches(
            ws.engine.new_state(),
            &Matcher::PackagePrefix(PkgBuf::from("")),
            Discovery::Complete,
        )
        .await?;
    assert!(
        !mismatches.is_empty(),
        "go's listing of test_run is reported"
    );
    for m in &mismatches {
        assert!(
            matches!(
                m,
                ListedFactMismatch::NotResolver { addr, provider, resolved_by }
                    if addr.name == "test_run" && provider == "go" && resolved_by == "buildfile"
            ),
            "{mismatches:#?}"
        );
    }
    Ok(())
}

// `test_run` runs the one test its address names, anchored (TestA, not
// TestAB); `test_file` runs the alternation. Under `pre_run` the value
// reaches the binary from the environment, one argv element whatever it
// holds: no shell reads it, so a quote and a command substitution are inert,
// and the binary's no-match exit (D16) is what fails the run.
#[tokio::test]
async fn plugin_go_test_run_runs_one_test() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("attached")?)?;
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;

    let out = out_dir(tmp.path(), "run")?;
    let exit = invoke(
        &ws,
        addr("two", "test_run", &[("test", "TestA"), ("v", "host")]),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran(&out), ["TestA"]);

    let out = out_dir(tmp.path(), "file")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "test_file",
            &[("test", "TestA|TestB"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran(&out), ["TestA", "TestB"]);

    // The external binary.
    let out = out_dir(tmp.path(), "xtest")?;
    let exit = invoke(
        &ws,
        addr("two", "xtest_run", &[("test", "TestX"), ("v", "host")]),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));

    // `pre_run`: bash. The caller's `./test_binary` in `wrap` records its
    // argv, one per line, then runs the real binary.
    for name in ["test", "test_run"] {
        let spec = must_resolve(&ws, &host("pre", name)).await?;
        assert_eq!(spec.driver, "bash", "{name}");
    }
    let wrap = out_dir(tmp.path(), "wrap")?;
    hcore::fsutil::write_executable(
        &wrap.join("test_binary"),
        b"#!/bin/sh\n\
          printf '%s\\n' \"$@\" > \"$HEPH_TEST_OUT/argv\"\n\
          cd \"$HEPH_TEST_REAL\" || exit 97\n\
          exec ./test_binary \"$@\"\n",
    )?;
    let pwned = tmp.path().join("pwned");
    for (test, code) in [
        ("TestPre".to_string(), 0),
        (format!("a'b$(touch {})", pwned.display()), 1),
    ] {
        let out = out_dir(tmp.path(), &format!("pre{code}"))?;
        let exit = invoke(
            &ws,
            addr("pre", "test_run", &[("test", &test), ("v", "host")]),
            &[(TEST_OUT, &out), ("HEPH_TEST_WRAP", &wrap)],
        )
        .await?;
        let stderr = std::fs::read_to_string(out.join("stderr")).unwrap_or_default();
        assert_eq!(exit, Exit::Code(code), "{test}: {stderr}");
        let argv = std::fs::read_to_string(out.join("argv"))
            .with_context(|| format!("{test}: the wrapper never ran: {stderr}"))?;
        assert_eq!(
            argv.lines().collect::<Vec<_>>(),
            ["-test.run", &format!("^(?:{test})$")],
            "{test}"
        );
        if code == 1 {
            assert!(
                stderr.contains("heph: -test.run matched no test in example.com/attached/pre"),
                "{test}: {stderr}"
            );
        }
    }
    assert!(!pwned.exists(), "a shell ran the value");
    Ok(())
}

/// Restores a file's mode when dropped, so the workspace can be removed.
struct RestoreMode(Vec<(PathBuf, std::fs::Permissions)>);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        for (path, mode) in &self.0 {
            // Best effort: a failure leaves a file the tempdir cannot remove.
            if let Err(e) = std::fs::set_permissions(path, mode.clone()) {
                eprintln!("restoring the mode of {}: {e}", path.display());
            }
        }
    }
}

/// What a resolved spec says, comparable: driver, config, labels and meta.
type Resolved = (
    String,
    BTreeMap<String, Value>,
    Vec<String>,
    Option<hplugin::provider::MetaDecl>,
);

fn resolved(spec: &EngineTargetSpec) -> Resolved {
    (
        spec.driver.clone(),
        spec.config
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        spec.labels.clone(),
        spec.meta.as_deref().map(TargetMeta::to_decl),
    )
}

/// The bound address of `family` this test resolves.
fn bound(family: &str) -> Addr {
    let mut args = vec![("test", "TestA"), ("v", "host")];
    if family.ends_with("_debug") {
        args.push(("port", "41234"));
    }
    addr("two", family, &args)
}

// I5: `get` of a bound family opens no `_test.go`. The test name comes from
// the address and the files from `go list`, which runs as the `_golist`
// target. Once a request has resolved that, the package's test files are made
// unreadable to this process (the provider runs in it), and in that request
// every family still resolves and parses, to exactly what it resolved to
// while they were readable: nothing the provider returns came from them, and
// any open of one would have failed. `_golist` is not resolved again in that
// request, which is the "may run as a target" half of the row.
#[tokio::test]
async fn plugin_go_get_opens_no_test_file() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    require_go!();
    let ws = make_workspace(fixture("attached")?)?;

    // The answers while the files are readable, from a request of their own.
    let mut readable = Vec::new();
    let before = ws.engine.new_state();
    for family in FAMILIES {
        let spec = ws
            .engine
            .clone()
            .get_spec(before.clone(), &bound(family))
            .await?;
        readable.push(resolved(&spec));
    }
    drop(before);

    let rs = ws.engine.new_state();
    ws.engine
        .clone()
        .get_spec(rs.clone(), &host("two", "test"))
        .await?;

    let test_files = ["two_test.go", "two_x_test.go"].map(|f| ws.dir.path().join("two").join(f));
    let mut restore = RestoreMode(Vec::new());
    for path in &test_files {
        let mode = std::fs::metadata(path)?.permissions();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000))?;
        restore.0.push((path.clone(), mode));
    }
    if std::fs::read(&test_files[0]).is_ok() {
        eprintln!("skipping: mode 000 does not stop this user reading a file (root?)");
        return Ok(());
    }

    for (family, readable) in FAMILIES.into_iter().zip(&readable) {
        let bound = bound(family);
        let spec = ws
            .engine
            .clone()
            .get_spec(rs.clone(), &bound)
            .await
            .with_context(|| format!("get {bound}"))?;
        assert!(spec.meta.is_some(), "{bound}");
        assert_eq!(&resolved(&spec), readable, "{bound}");
        ws.engine
            .clone()
            .get_def(rs.clone(), &bound)
            .await
            .with_context(|| format!("parse {bound}"))?;
    }
    drop(restore);
    Ok(())
}

/// Copies the test binary out of `build_test`'s artifact into `dir`.
fn extract_test_binary(result: &heph::engine::EResult, dir: &Path) -> anyhow::Result<PathBuf> {
    use std::io::Read as _;

    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            let entry = entry?;
            if let heph::hartifactcontent::WalkEntryKind::File {
                mut data, x: true, ..
            } = entry.kind
            {
                let mut buf = Vec::new();
                data.read_to_end(&mut buf)?;
                let dest = dir.join("two.test");
                // Written by hand, so it needs the same writable-fd barrier
                // `unpack` gives the rest of the tree (ETXTBSY otherwise).
                hcore::fsutil::write_executable(&dest, &buf)?;
                return Ok(dest);
            }
        }
    }
    anyhow::bail!("no executable artifact in build_test's output")
}

struct Outcome {
    code: Option<i32>,
    stderr: String,
    stdout: String,
}

fn run(bin: &Path, args: &[&str]) -> anyhow::Result<Outcome> {
    let out = std::process::Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("run {} {args:?}", bin.display()))?;
    Ok(Outcome {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

const NO_MATCH: &str = "heph: -test.run matched no test in example.com/attached/two";

#[tokio::test]
async fn plugin_go_testmain_no_match_exits_1() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//two:build_test@v=host").await?;
    let tmp = tempfile::tempdir().context("tempdir for the test binary")?;
    let bin = extract_test_binary(&result, tmp.path())?;

    // A filter that matches nothing fails, and says why.
    for args in [
        &["-test.run", "^TestGone$"][..],
        &["-test.run=^TestGone$"],
        &["--test.run", "TestGone"],
        // The value flags before it are skipped with their values.
        &["-test.v", "-test.count", "1", "-test.run", "^TestGone$"],
        // The last -test.run wins.
        &["-test.run", "^TestA$", "-test.run", "^TestGone$"],
        // Benchmarks are not tests: `-test.run` does not select them.
        &["-test.run", "^BenchmarkB$"],
        // The space is rewritten to `_` as testing does; no test is `Test_A`.
        &["-test.run", "Test A"],
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(1), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains(NO_MATCH),
            "{args:?}: stderr must name the binary: {}",
            out.stderr
        );
    }

    // Whatever Go would run, runs.
    for args in [
        &["-test.run", "^TestA$"][..],
        &["-test.run", "^TestA$", "-test.v"],
        &["-test.run", "TestGone|^TestB$"],
        // Only the top-level element is matched: TestA exists.
        &["-test.run", "^TestA$/^sub$"],
        &["-test.run", "^TestA$/^gone$"],
        // A `|` inside a group is not a top-level alternative.
        &["-test.run", "^(TestGone|TestB)$"],
        // No filter, or an empty one, runs everything.
        &[],
        &["-test.run="],
        // The benchmark idiom selects no test on purpose.
        &[
            "-test.run",
            "^$",
            "-test.bench",
            ".",
            "-test.benchtime",
            "1x",
        ],
        &["-test.list", ".", "-test.run", "^TestGone$"],
        // Flags end at `--`: what follows is not a filter.
        &["-test.run", "^TestA$", "--", "-test.run", "^TestGone$"],
        // ... and at the first argument that is not a flag.
        &["-test.run", "^TestA$", "positional", "-test.run=^TestGone$"],
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(0), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(!out.stderr.contains("heph:"), "{args:?}: {}", out.stderr);
    }

    // A pattern that does not compile is left to testing to report.
    let out = run(&bin, &["-test.run", "["])?;
    assert_ne!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(!out.stderr.contains("heph:"), "{}", out.stderr);
    assert!(
        out.stderr.contains("invalid regexp"),
        "testing reports the pattern: {}",
        out.stderr
    );
    Ok(())
}
