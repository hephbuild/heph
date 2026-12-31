#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! What plugin-go attaches to a package's tests, end to end:
//! - the `doc` and file list on the cached `test` / `xtest`;
//! - the four entrypoint families of each test binary, and what running one
//!   does;
//! - the check in the generated testmain, which fails a run whose filter
//!   matches nothing. Without it, an editor button for a deleted test passes.
//!
//! An entrypoint runs on the caller's own fds. So the tests of the fixture
//! (`testdata/attached`) record what ran in a file, in the directory that
//! `$HEPH_TEST_OUT` names.

mod common;

use anyhow::Context as _;
use common::{HOST_DLV, fixture, make_workspace, make_workspace_with_dlv, require_go};
use futures::TryStreamExt as _;
use hcore::hmemoizer::downcast_chain_ref;
use hcore::htvalue::Value;
use hcore::process::Exit;
use heph::engine::ParamError;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::listed::ListedFactMismatch;
use heph::engine::request_state::RequestState;
use heph::engine::spec::EngineTargetSpec;
use heph::engine::{
    Discovery, InvocationId, InvokeOutcome, InvokeRequest, OutputMatcher, ResultOptions,
};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use hplugin::provider::{EntryKind, TargetMeta};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The entrypoint families plugin-go declares beside a package's tests.
const FAMILIES: [&str; 8] = [
    "test_run",
    "test_file",
    "test_debug",
    "bench_run",
    "xtest_run",
    "xtest_file",
    "xtest_debug",
    "xbench_run",
];

/// The pattern in the attach entry of every test family. It is a copy, so a
/// change to plugin-go's pattern must also change this test.
const GO_TEST: &str = r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)";

/// The pattern in the attach entry of the bench families, copied like
/// [`GO_TEST`].
const GO_BENCH: &str = r"^func (Benchmark(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.B\)";

/// Whether `family` is a bench family, `bench_run` / `xbench_run`.
fn is_bench(family: &str) -> bool {
    family.ends_with("bench_run")
}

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

/// `deps` with each `bin` address moved into the variant's debug tree
/// (`debug=1`). A debug family runs that binary instead of `:test`'s.
fn in_debug_tree(deps: &Value) -> anyhow::Result<Value> {
    let Value::Map(deps) = deps else {
        anyhow::bail!("deps is not a map: {deps:?}");
    };
    let mut deps = deps.clone();
    let Some(Value::List(bins)) = deps.get_mut("bin") else {
        anyhow::bail!("deps has no bin list: {deps:?}");
    };
    for bin in bins {
        let Value::String(s) = bin else {
            anyhow::bail!("a bin is not an address: {bin:?}");
        };
        let a = parse_addr(s)?;
        let mut args = a.args.clone();
        args.insert("debug".to_string(), "1".to_string());
        *s = Addr::new(a.package.clone(), a.name.clone(), args).format();
    }
    Ok(Value::Map(deps))
}

/// `//<pkg>:<name>@v=host`.
fn host(pkg: &str, name: &str) -> Addr {
    addr(pkg, name, &[("v", "host")])
}

/// The cached runner of a family's test binary: what CI runs.
fn runner_of(family: &str) -> &'static str {
    if family.starts_with('x') {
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
    invoke_in(ws, ws.engine.new_state(), addr, env).await
}

/// [`invoke`] in the request `rs`, so its build events reach `rs`'s sender.
async fn invoke_in(
    ws: &htestkit::Workspace,
    rs: Arc<RequestState>,
    addr: Addr,
    env: &[(&str, &Path)],
) -> anyhow::Result<Exit> {
    invoke_bound(
        ws,
        rs,
        addr,
        env,
        hplugin::driver::EndpointBinding::default(),
        None,
    )
    .await
}

/// [`invoke_in`] with the ports `heph run --endpoint` binds and, when given,
/// the ID `heph run --invocation` names the run's sandbox by.
async fn invoke_bound(
    ws: &htestkit::Workspace,
    rs: Arc<RequestState>,
    addr: Addr,
    env: &[(&str, &Path)],
    endpoints: hplugin::driver::EndpointBinding,
    invocation: Option<InvocationId>,
) -> anyhow::Result<Exit> {
    let mut req = invoke_request(ws, addr, env).with_endpoints(endpoints);
    if let Some(id) = invocation {
        req = req.with_invocation(id, None);
    }
    invoke_request_in(ws, rs, req).await
}

/// [`invoke`] with `args` after the address: `heph run <addr> -- <args>`.
async fn invoke_args(
    ws: &htestkit::Workspace,
    addr: Addr,
    args: &[&str],
    env: &[(&str, &Path)],
) -> anyhow::Result<Exit> {
    let mut req = invoke_request(ws, addr, env);
    req.args = args.iter().map(OsString::from).collect();
    invoke_request_in(ws, ws.engine.new_state(), req).await
}

/// The request `heph run <addr>` makes from the workspace root, with a
/// caller environment of `PATH` and `env`.
fn invoke_request(ws: &htestkit::Workspace, addr: Addr, env: &[(&str, &Path)]) -> InvokeRequest {
    let mut caller: Vec<(OsString, OsString)> = vec![("PATH".into(), "/usr/bin:/bin".into())];
    caller.extend(
        env.iter()
            .map(|(k, v)| (OsString::from(k), v.as_os_str().to_owned())),
    );
    InvokeRequest::new(addr, ws.dir.path(), caller)
}

/// Runs `req` in the request `rs`, to the tool's exit.
async fn invoke_request_in(
    ws: &htestkit::Workspace,
    rs: Arc<RequestState>,
    req: InvokeRequest,
) -> anyhow::Result<Exit> {
    let shown = req.addr.format();
    match Arc::clone(&ws.engine)
        .invoke(rs, req)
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

// The cached `test` / `xtest` have a doc and the test files of their binary.
// Each binary gets four families, which copy the deps and env of its cached
// target but not `pass_env` and `runtime_pass_env`. A package whose tests run
// under a runner gets no family. A user target with a family's name wins.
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
    // Delve is configured here, but nothing builds it.
    // `go_debug_without_dlv_resolves_and_fails_to_run` covers the unset option.
    let ws = make_workspace_with_dlv(dir)?;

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
        assert!(
            meta.params.is_empty() && meta.endpoints.is_empty(),
            "{name}"
        );
        assert_eq!(files(meta), [[file]], "{name}");
        assert!(
            matches!(meta.attach[0].kind(), EntryKind::File),
            "{name}: {:?}",
            meta.attach[0]
        );
    }

    for family in FAMILIES {
        let ci = must_resolve(&ws, &host("two", runner_of(family))).await?;
        // `:test` must have what the entrypoints drop. Otherwise the checks
        // below would prove nothing.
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
        assert_eq!(
            spec.labels,
            ["test-entrypoint", "go-test-entrypoint"],
            "{family}"
        );
        assert_eq!(spec.driver, ci.driver, "{family}");
        assert_eq!(
            spec.config.get("entrypoint"),
            Some(&Value::Bool(true)),
            "{family}"
        );
        // A debug family runs the same binary from the debug tree.
        let want_deps = if family.ends_with("_debug") {
            ci.config.get("deps").map(in_debug_tree).transpose()?
        } else {
            ci.config.get("deps").cloned()
        };
        assert_eq!(spec.config.get("deps").cloned(), want_deps, "{family}");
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
        let (param, pattern) = if is_bench(family) {
            ("bench", GO_BENCH)
        } else {
            ("test", GO_TEST)
        };
        let required = meta
            .params
            .get(param)
            .unwrap_or_else(|| panic!("{family}: no {param} param"));
        assert!(required.is_required(), "{family}");
        let doc = meta.doc.as_ref().expect("a doc");
        let (title, bind) = match family.rsplit('_').next() {
            Some("run") if is_bench(family) => ("Run benchmark", "{symbol}"),
            Some("run") => ("Run test", "{symbol}"),
            Some("file") => ("Run this file's tests", "{symbols}"),
            Some("debug") => ("Debug test", "{symbol}"),
            other => panic!("{family}: {other:?}"),
        };
        assert_eq!(&**doc.title(), title, "{family}");
        // `:test` runs no benchmark, so a bench family names no CI run.
        let last_line = if is_bench(family) {
            "Runs in your environment, uncached.".to_string()
        } else {
            format!(
                "Runs in your environment, uncached; CI runs `:{}`.",
                runner_of(family)
            )
        };
        assert!(doc.body().ends_with(&last_line), "{family}: {doc:?}");
        if family.ends_with("_debug") {
            let [debug] = &meta.endpoints[..] else {
                panic!("{family}: one endpoint: {:?}", meta.endpoints)
            };
            assert_eq!(debug.name.as_str(), "debug");
            assert_eq!(&*debug.protocol, "delve");
            assert_eq!(debug.port.get(), 2345);
            assert_eq!(meta.params.len(), 1, "{family}");
        } else {
            assert!(meta.endpoints.is_empty(), "{family}");
            assert_eq!(meta.params.len(), 1, "{family}");
        }
        let file = if family.starts_with('x') {
            "two_x_test.go"
        } else {
            "two_test.go"
        };
        assert_eq!(files(meta), [[file]], "{family}");
        let entry = &meta.attach[0];
        let EntryKind::Pattern(declared) = entry.kind() else {
            panic!("{family}: {entry:?}");
        };
        assert_eq!(&**declared.source(), pattern, "{family}");
        let binds: Vec<(&str, &str)> = entry
            .bind()
            .iter()
            .map(|(k, t)| (&**k, &**t.source()))
            .collect();
        assert_eq!(binds, [(param, bind)], "{family}");
    }

    // Under a runner, the cached `test` keeps its files, and no family
    // resolves.
    let test = must_resolve(&ws, &host("pre", "test")).await?;
    assert_eq!(
        test.config.get("runner"),
        Some(&Value::String("//:runner".into()))
    );
    assert_eq!(files(meta(&test)), [["pre_test.go"]]);
    for family in ["test_run", "test_file", "test_debug", "bench_run"] {
        assert!(
            resolve(&ws, &host("pre", family)).await?.is_none(),
            "{family} under a runner"
        );
    }

    // A user target with a family's name wins. The engine asks the buildfile
    // provider first, and it answers the name under any args, so the bare
    // `test_run` is the user's. Go also lists `test_run` with variant args,
    // which the user's target refuses: it declares no params, and the
    // buildfile provider declares no address args. A selection skips such a
    // listing, a run that names it fails, and `heph validate` reports each one.
    // The other families stay plugin-go's.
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
    let mut refused = Vec::new();
    for a in addrs
        .iter()
        .filter(|a| a.package.as_str() == "two" && a.name == "test_run")
    {
        if a.args.is_empty() {
            let spec = must_resolve(&ws, a).await?;
            user.push((a.format(), spec.provider.clone()));
            continue;
        }
        assert!(
            resolve(&ws, a).await?.is_none(),
            "{a}: a selection resolves a listing the user's target refuses"
        );
        let err = ws
            .engine
            .clone()
            .get_spec(ws.engine.new_state(), a)
            .await
            .err()
            .with_context(|| format!("{a}: resolved with args the user's target lacks"))?;
        assert!(
            matches!(
                downcast_chain_ref::<ParamError>(&err),
                Some(ParamError::UndeclaredArg { arg, declared, provider_args, .. })
                    if arg == "v" && declared.is_empty() && provider_args.is_empty()
            ),
            "{a}: {err:#}"
        );
        refused.push(a.format());
    }
    assert_eq!(
        user,
        [("//two:test_run".to_owned(), "buildfile".to_owned())],
        "the user's target is listed, and is the buildfile provider's"
    );
    assert!(!refused.is_empty(), "go lists its test_run too");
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
    let mut reported = Vec::new();
    for m in &mismatches {
        match m {
            ListedFactMismatch::ArgsRefused {
                addr,
                provider,
                answered_by,
                arg,
            } if addr.name == "test_run"
                && provider == "go"
                && answered_by == "buildfile"
                && arg == "v" =>
            {
                reported.push(addr.format());
            }
            // Go's listing of the bare name, if it has one, is the user's.
            ListedFactMismatch::NotResolver {
                addr,
                provider,
                resolved_by,
            } if addr.name == "test_run"
                && addr.args.is_empty()
                && provider == "go"
                && resolved_by == "buildfile" => {}
            other => panic!("{other}: {mismatches:#?}"),
        }
    }
    reported.sort();
    refused.sort();
    refused.dedup();
    assert_eq!(reported, refused, "each refused listing is reported");
    Ok(())
}

// `test_run` runs only the test that its address names: TestA, not TestAB.
// `test_file` runs each test of its alternation. Under `pre_run`, the value
// reaches the binary through the environment and is always one argv element.
// No shell evaluates it, so a quote or a command substitution has no effect.
// Such a run fails because the binary finds no test that matches.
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
            let said = format!(
                "heph: -test.run \"^(?:{test})$\" matched no test in example.com/attached/pre; \
                 heph inspect file <file> lists its tests"
            );
            assert!(stderr.contains(&said), "{test}: {stderr}");
        }
    }
    assert!(!pwned.exists(), "a shell ran the value");
    Ok(())
}

// The testmain checks that `-test.run` matches a test whenever it is given and
// is not `^$`, even when the caller adds a `-test.bench` after `--`. It checks
// `-test.bench` only in bench mode, which is `-test.run ^$`.
#[tokio::test]
async fn plugin_go_test_run_checks_its_filter_beside_a_bench_flag() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("attached")?)?;
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;

    // The named test does not exist, and `-test.bench .` matches a benchmark.
    // The benchmarks run, no test does, and the run fails.
    let out = out_dir(tmp.path(), "gone")?;
    let exit = invoke_args(
        &ws,
        addr("two", "test_run", &[("test", "TestGone"), ("v", "host")]),
        &["-test.bench", ".", "-test.benchtime", "1x"],
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1));
    let recorded = ran(&out);
    assert!(
        recorded.iter().all(|name| name.starts_with("Benchmark")),
        "no test ran: {recorded:?}"
    );

    // `pre` has no benchmark: the test still runs, and passes.
    let no_wrap = Path::new("");
    let out = out_dir(tmp.path(), "benchless")?;
    let exit = invoke_args(
        &ws,
        addr("pre", "test_run", &[("test", "TestPre"), ("v", "host")]),
        &["-test.bench=."],
        &[(TEST_OUT, &out), ("HEPH_TEST_WRAP", no_wrap)],
    )
    .await?;
    let stderr = std::fs::read_to_string(out.join("stderr")).unwrap_or_default();
    assert_eq!(exit, Exit::Code(0), "{stderr}");
    assert!(!stderr.contains("heph:"), "{stderr}");

    // When the test does not exist either, the message names `-test.run`, not
    // `-test.bench`.
    let out = out_dir(tmp.path(), "benchless_gone")?;
    let exit = invoke_args(
        &ws,
        addr("pre", "test_run", &[("test", "TestGone"), ("v", "host")]),
        &["-test.bench", "."],
        &[(TEST_OUT, &out), ("HEPH_TEST_WRAP", no_wrap)],
    )
    .await?;
    let stderr = std::fs::read_to_string(out.join("stderr")).unwrap_or_default();
    assert_eq!(exit, Exit::Code(1), "{stderr}");
    assert!(
        stderr.contains(
            "heph: -test.run \"^(?:TestGone)$\" matched no test in example.com/attached/pre; \
             heph inspect file <file> lists its tests"
        ),
        "{stderr}"
    );

    // Bench mode on a binary with no benchmark fails. The last `-test.run`
    // wins, so with `^$` the check applies to `-test.bench`.
    let out = out_dir(tmp.path(), "benchless_bench")?;
    let exit = invoke_args(
        &ws,
        addr("pre", "test_run", &[("test", "TestPre"), ("v", "host")]),
        &["-test.run", "^$", "-test.bench", "."],
        &[(TEST_OUT, &out), ("HEPH_TEST_WRAP", no_wrap)],
    )
    .await?;
    let stderr = std::fs::read_to_string(out.join("stderr")).unwrap_or_default();
    assert_eq!(exit, Exit::Code(1), "{stderr}");
    assert!(
        stderr.contains(
            "heph: -test.bench \".\" matched no benchmark in example.com/attached/pre; \
             heph inspect file <file> lists its benchmarks"
        ),
        "{stderr}"
    );

    // A known limit: the filter is wrapped as `^(?:<test>)$`, so a `/` in it
    // is not a level separator and a subtest selection reaches nothing. TestA
    // has a `sub`; `TestA/sub` matches no top-level test and fails.
    let out = out_dir(tmp.path(), "subtest")?;
    let exit = invoke(
        &ws,
        addr("two", "test_run", &[("test", "TestA/sub"), ("v", "host")]),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1));
    assert_eq!(ran(&out), Vec::<String>::new(), "nothing ran");
    Ok(())
}

/// The distinct names under `out` that recorded themselves: a benchmark
/// records once per call, and `testing` calls it several times.
fn ran_once(out: &Path) -> Vec<String> {
    let mut ran = ran(out);
    ran.dedup();
    ran
}

/// The 1-based line of `two/two_test.go` that declares `func <name>(`.
fn two_test_line(name: &str) -> anyhow::Result<u32> {
    let decl = format!("func {name}(");
    let at = TWO_TEST_GO
        .lines()
        .position(|l| l.starts_with(&decl))
        .with_context(|| format!("two_test.go declares no {name}"))?;
    Ok(u32::try_from(at + 1)?)
}

// `bench_run` runs only the benchmark that its address names: BenchmarkA, not
// BenchmarkAB. It runs no test, because `-test.run ^$` selects none. In that
// mode the testmain checks `-test.bench` against the benchmarks, so naming a
// benchmark that does not exist fails the run. `xbench_run` does the same for
// the external test package.
//
// A Benchmark line gets a `bench_run` row and no `test_run` row. A Test line
// gets no `bench_run` row. `heph inspect file` and codeLens show the same row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_go_bench_run_runs_one_benchmark() -> anyhow::Result<()> {
    use heph::engine::{EngineLsp, FileView};
    use hplugin::lsp::{FileTargetsQuery, LspEngine as _, row_json};

    require_go!();
    let ws = make_workspace(fixture("attached")?)?;
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;

    let out = out_dir(tmp.path(), "bench")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "bench_run",
            &[("bench", "BenchmarkA"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran_once(&out), ["BenchmarkA"], "one benchmark and no test");

    let out = out_dir(tmp.path(), "xbench")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "xbench_run",
            &[("bench", "BenchmarkX"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran_once(&out), ["BenchmarkX"]);

    // Naming a benchmark that does not exist fails the run. Without the check,
    // the run would do nothing and pass. `two` has other benchmarks; `pre` has
    // a `pre_run`, which keeps the binary's stderr.
    let out = out_dir(tmp.path(), "bench_gone")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "bench_run",
            &[("bench", "BenchmarkGone"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1));
    assert_eq!(ran_once(&out), Vec::<String>::new(), "nothing ran");

    let out = out_dir(tmp.path(), "pre_bench_gone")?;
    let exit = invoke(
        &ws,
        addr(
            "pre",
            "bench_run",
            &[("bench", "BenchmarkGone"), ("v", "host")],
        ),
        // `pre_run` runs under `set -u`, so the variable must be set. It is
        // empty, so nothing wraps the binary.
        &[(TEST_OUT, &out), ("HEPH_TEST_WRAP", Path::new(""))],
    )
    .await?;
    let stderr = std::fs::read_to_string(out.join("stderr")).unwrap_or_default();
    assert_eq!(exit, Exit::Code(1), "{stderr}");
    assert!(
        stderr.contains(
            "heph: -test.bench \"^(?:BenchmarkGone)$\" matched no benchmark in \
             example.com/attached/pre; heph inspect file <file> lists its benchmarks"
        ),
        "{stderr}"
    );

    // An alternation selects each of its benchmarks: the wrap is a group.
    let out = out_dir(tmp.path(), "bench_alt")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "bench_run",
            &[("bench", "BenchmarkA|BenchmarkB"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran_once(&out), ["BenchmarkA", "BenchmarkB"]);

    // A known limit: inside `^(?:<bench>)$` a `/` is not a level separator,
    // so a sub-benchmark selection matches no top-level benchmark and fails.
    let out = out_dir(tmp.path(), "bench_sub")?;
    let exit = invoke(
        &ws,
        addr(
            "two",
            "bench_run",
            &[("bench", "BenchmarkA/sub"), ("v", "host")],
        ),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1));
    assert_eq!(ran_once(&out), Vec::<String>::new(), "nothing ran");

    // `heph inspect file two/two_test.go`.
    let file = "two/two_test.go";
    let found = Arc::clone(&ws.engine)
        .file_targets(ws.engine.new_state(), file, None, None, false)
        .await?;
    let shown: Vec<(Option<u32>, String)> = found
        .rows
        .iter()
        .map(|r| (r.at.line(), r.addr.format()))
        .collect();
    // Every variant that the host declares gets its own row: Linux CI lists
    // `linux_amd64`, `linux_amd64_pie`, … beside `host`. The runs above use
    // `host`, so the test reads only its rows.
    let host = |a: &Addr| a.args.get("v").map(String::as_str) == Some("host");
    let at = |line: u32| -> Vec<&Addr> {
        found
            .rows
            .iter()
            .filter(|r| r.at.line() == Some(line) && host(&r.addr))
            .map(|r| &r.addr)
            .collect()
    };
    let bench_line = two_test_line("BenchmarkA")?;
    let [bench] = at(bench_line)[..] else {
        panic!("one row on BenchmarkA's line {bench_line}: {shown:#?}");
    };
    assert_eq!(bench.name, "bench_run", "{shown:#?}");
    assert_eq!(
        bench.args.get("bench").map(String::as_str),
        Some("BenchmarkA")
    );
    let row = found
        .rows
        .iter()
        .find(|r| &r.addr == bench)
        .context("the bench row")?;
    assert_eq!(&*row.title, "Run benchmark");
    assert_eq!(row.argv[1..], ["run".to_string(), bench.format()]);
    assert!(row.entrypoint);
    for name in ["BenchmarkB", "BenchmarkAB"] {
        let names: Vec<&str> = at(two_test_line(name)?)
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, ["bench_run"], "{name}: {shown:#?}");
    }
    let test_line = two_test_line("TestA")?;
    let names: BTreeSet<&str> = at(test_line).iter().map(|a| a.name.as_str()).collect();
    assert!(names.contains("test_run"), "{shown:#?}");
    assert!(!names.contains("bench_run"), "{shown:#?}");

    // codeLens uses the same resolver. A lens is a row at the row's line. It
    // has the row's title, and its argument is the row's JSON.
    let cli = serde_json::to_value(FileView::from(&found))?;
    let lsp = EngineLsp::new(Arc::clone(&ws.engine));
    let answer = tokio::task::spawn_blocking(move || {
        lsp.file_targets(FileTargetsQuery {
            file: file.to_owned(),
            text: None,
            line: Some(bench_line),
            explain: false,
        })
    })
    .await?
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let lens = answer
        .rows
        .iter()
        .find(|r| r.at.line() == Some(bench_line) && host(&r.addr))
        .context("a lens on BenchmarkA's line")?;
    assert_eq!(&lens.addr, bench);
    assert_eq!(&*lens.title, "Run benchmark");
    let lens_json = row_json(lens)?;
    let cli_row = cli["rows"]
        .as_array()
        .context("rows")?
        .iter()
        .find(|r| r["addr"] == bench.format())
        .context("the CLI's bench row")?;
    assert_eq!(&lens_json, cli_row, "the lens runs the CLI's row");
    assert!(
        !answer
            .rows
            .iter()
            .any(|r| r.at.line() == Some(bench_line) && r.addr.name == "test_run"),
        "no test_run lens on a Benchmark line"
    );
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

/// The driver, config, labels and meta of a resolved spec, for comparison.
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
    let (param, value) = if is_bench(family) {
        ("bench", "BenchmarkA")
    } else {
        ("test", "TestA")
    };
    addr("two", family, &[(param, value), ("v", "host")])
}

// `get` of a bound family opens no `_test.go`. The test name comes from the
// address. The files come from `go list`, which runs as the `_golist` target
// and may read them.
//
// One request resolves `_golist` first and does not resolve it again. The test
// then makes the package's test files unreadable to this process, in which the
// provider runs. In the same request, every family must still resolve and
// parse, to the same result as when the files were readable.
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
                // `unpack` does not write this file, so it needs the same
                // protection against an open writable fd that `unpack` gives.
                // Without it, running the file can fail with ETXTBSY.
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

/// The testmain's message when `-test.run` `pattern` matches no test in `two`.
fn no_match(pattern: &str) -> String {
    format!(
        "heph: -test.run \"{pattern}\" matched no test in example.com/attached/two; \
         heph inspect file <file> lists its tests"
    )
}

/// The testmain's message when `-test.bench` `pattern` matches no benchmark in
/// `two`.
fn no_bench_match(pattern: &str) -> String {
    format!(
        "heph: -test.bench \"{pattern}\" matched no benchmark in example.com/attached/two; \
         heph inspect file <file> lists its benchmarks"
    )
}

#[tokio::test]
async fn plugin_go_testmain_no_match_exits_1() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//two:build_test@v=host").await?;
    let tmp = tempfile::tempdir().context("tempdir for the test binary")?;
    let bin = extract_test_binary(&result, tmp.path())?;

    // A filter that matches nothing fails, and says why: the flag, the
    // pattern as given, the binary and where to look next.
    for (args, pattern) in [
        (&["-test.run", "^TestGone$"][..], "^TestGone$"),
        (&["-test.run=^TestGone$"], "^TestGone$"),
        (&["--test.run", "TestGone"], "TestGone"),
        // The value flags before it are skipped with their values.
        (
            &["-test.v", "-test.count", "1", "-test.run", "^TestGone$"],
            "^TestGone$",
        ),
        // The last -test.run wins.
        (
            &["-test.run", "^TestA$", "-test.run", "^TestGone$"],
            "^TestGone$",
        ),
        // Benchmarks are not tests: `-test.run` does not select them.
        (&["-test.run", "^BenchmarkB$"], "^BenchmarkB$"),
        // The space is rewritten to `_` as testing does; no test is `Test_A`.
        (&["-test.run", "Test A"], "Test A"),
        // `-test.run` is checked whatever `-test.bench` says: the benchmarks
        // run, and the run still fails.
        (
            &[
                "-test.run",
                "^TestGone$",
                "-test.bench",
                ".",
                "-test.benchtime",
                "1x",
            ],
            "^TestGone$",
        ),
        // The wrap the test families use: inside the group a `/` is not a
        // level separator, so a subtest selection matches no test.
        (&["-test.run", "^(?:TestA/sub)$"], "^(?:TestA/sub)$"),
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(1), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains(&no_match(pattern)),
            "{args:?}: stderr must name the pattern and the binary: {}",
            out.stderr
        );
    }

    // In bench mode (`-test.run ^$`), a `-test.bench` that matches no
    // benchmark fails the same way.
    for (args, pattern) in [
        (
            &["-test.run", "^$", "-test.bench", "^(?:BenchmarkGone)$"][..],
            "^(?:BenchmarkGone)$",
        ),
        (
            &["-test.run=^$", "-test.bench=BenchmarkGone"],
            "BenchmarkGone",
        ),
        // The last -test.bench wins.
        (
            &[
                "-test.run",
                "^$",
                "-test.bench",
                "BenchmarkA",
                "-test.bench",
                "^BenchmarkGone$",
            ],
            "^BenchmarkGone$",
        ),
        // Tests are not benchmarks: `-test.bench` does not select them.
        (&["-test.run", "^$", "-test.bench", "^TestA$"], "^TestA$"),
        // The wrap `bench_run` uses: a sub-benchmark selection matches none.
        (
            &["-test.run", "^$", "-test.bench", "^(?:BenchmarkA/sub)$"],
            "^(?:BenchmarkA/sub)$",
        ),
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(1), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains(&no_bench_match(pattern)),
            "{args:?}: stderr must name the pattern and the binary: {}",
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
        // `-test.run ^$` alone selects no test on purpose, and is not checked.
        &["-test.run", "^$"],
        // Bench mode selects no test on purpose, so only `-test.bench` is
        // checked.
        &[
            "-test.run",
            "^$",
            "-test.bench",
            ".",
            "-test.benchtime",
            "1x",
        ],
        &[
            "-test.run",
            "^$",
            "-test.bench",
            "^(?:BenchmarkA)$",
            "-test.benchtime",
            "1x",
        ],
        // Only the top-level element is matched: BenchmarkA exists.
        &[
            "-test.run",
            "^$",
            "-test.bench",
            "^BenchmarkA$/^gone$",
            "-test.benchtime",
            "1x",
        ],
        // An alternation inside the wrap selects each benchmark it names.
        &[
            "-test.run",
            "^$",
            "-test.bench",
            "^(?:BenchmarkA|BenchmarkB)$",
            "-test.benchtime",
            "1x",
        ],
        // Outside bench mode only `-test.run` is checked. A `-test.bench` that
        // matches nothing passes.
        &["-test.run", "^TestA$", "-test.bench", "^BenchmarkGone$"],
        &["-test.bench=BenchmarkGone"],
        // An empty `-test.bench` runs no benchmark and is not checked.
        &["-test.run", "^TestA$", "-test.bench="],
        &["-test.run", "^$", "-test.bench="],
        &["-test.list", ".", "-test.run", "^TestGone$"],
        // Flags end at `--`: what follows is not a filter.
        &["-test.run", "^TestA$", "--", "-test.run", "^TestGone$"],
        // Flags also end at the first argument that is not a flag.
        &["-test.run", "^TestA$", "positional", "-test.run=^TestGone$"],
        // `-test.skip` is not checked. When it skips every test that the filter
        // matched, nothing runs, but the filter still names real tests.
        &["-test.run", "^TestA$", "-test.skip", "^TestA$"],
        &["-test.run", "^TestA$|^TestB$", "-test.skip", "TestA|TestB"],
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(0), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(!out.stderr.contains("heph:"), "{args:?}: {}", out.stderr);
    }

    // Go's `testing` reports a pattern that does not compile.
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

/// Writes a package `name` into the fixture copy at `dir`: a one-line
/// `name.go`, and `test_go` as its `name_test.go`.
fn write_package(dir: &Path, name: &str, test_go: &str) -> anyhow::Result<()> {
    let pkg = dir.join(name);
    std::fs::create_dir_all(&pkg).with_context(|| format!("create {name}"))?;
    std::fs::write(pkg.join(format!("{name}.go")), format!("package {name}\n"))
        .with_context(|| format!("write {name}.go"))?;
    std::fs::write(pkg.join(format!("{name}_test.go")), test_go)
        .with_context(|| format!("write {name}_test.go"))?;
    Ok(())
}

/// Builds `addr`'s test binary and copies it into `dir`.
async fn test_binary(ws: &htestkit::Workspace, addr: &str, dir: &Path) -> anyhow::Result<PathBuf> {
    let result = ws.run(addr).await?;
    extract_test_binary(&result, dir)
}

// With a `TestMain`, the no-match check runs after it returns, on the exit code
// that `m.Run()` left. A `TestMain` that calls `os.Exit(m.Run())` itself exits
// before the check. Its package then behaves as in Go: a filter that matches
// nothing passes. That is a known limit, and this test records it.
#[tokio::test]
async fn plugin_go_testmain_checks_after_a_test_main_returns() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    write_package(
        dir.path(),
        "mainret",
        "package mainret\n\n\
         import \"testing\"\n\n\
         func TestMain(m *testing.M) {\n\
         \tif code := m.Run(); code != 0 {\n\
         \t\tprintln(\"mainret: failed\")\n\
         \t}\n\
         }\n\n\
         func TestA(t *testing.T) {}\n",
    )?;
    write_package(
        dir.path(),
        "mainexit",
        "package mainexit\n\n\
         import (\n\t\"os\"\n\t\"testing\"\n)\n\n\
         func TestMain(m *testing.M) { os.Exit(m.Run()) }\n\n\
         func TestA(t *testing.T) {}\n",
    )?;
    let ws = make_workspace(dir)?;
    let tmp = tempfile::tempdir().context("tempdir for the test binaries")?;

    let ret_dir = out_dir(tmp.path(), "mainret")?;
    let ret = test_binary(&ws, "//mainret:build_test@v=host", &ret_dir).await?;
    let out = run(&ret, &["-test.run", "^TestA$"])?;
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    let out = run(&ret, &["-test.run", "^TestGone$"])?;
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains(
            "heph: -test.run \"^TestGone$\" matched no test in example.com/attached/mainret; \
             heph inspect file <file> lists its tests"
        ),
        "{}",
        out.stderr
    );

    let exit_dir = out_dir(tmp.path(), "mainexit")?;
    let exit = test_binary(&ws, "//mainexit:build_test@v=host", &exit_dir).await?;
    for args in [&["-test.run", "^TestA$"][..], &["-test.run", "^TestGone$"]] {
        let out = run(&exit, args)?;
        assert_eq!(out.code, Some(0), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(!out.stderr.contains("heph:"), "{args:?}: {}", out.stderr);
    }
    Ok(())
}

// Tests that run in parallel write the marks of the no-match check, and the
// testmain reads them after the run. The race detector must report neither,
// whether the filter matches (exit 0) or not (exit 1 and the check's message).
#[tokio::test]
async fn plugin_go_testmain_marks_are_race_free() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    let mut test_go = String::from("package par\n\nimport \"testing\"\n");
    for i in 0..8 {
        test_go.push_str(&format!(
            "\nfunc TestP{i}(t *testing.T) {{\n\
             \tt.Parallel()\n\
             \tt.Run(\"sub\", func(t *testing.T) {{ t.Parallel() }})\n\
             }}\n"
        ));
    }
    write_package(dir.path(), "par", &test_go)?;
    let ws = make_workspace(dir)?;
    let tmp = tempfile::tempdir().context("tempdir for the test binary")?;
    let bin = test_binary(&ws, "//par:build_test@race=1,v=host", tmp.path()).await?;

    for (args, code) in [
        (&["-test.parallel", "8"][..], 0),
        (&["-test.run", "^TestP", "-test.parallel", "8"], 0),
        (&["-test.run", "^TestGone$", "-test.parallel", "8"], 1),
    ] {
        let out = run(&bin, args)?;
        assert_eq!(
            out.code,
            Some(code),
            "{args:?}: {}{}",
            out.stdout,
            out.stderr
        );
        let all = format!("{}{}", out.stdout, out.stderr);
        assert!(!all.contains("DATA RACE"), "{args:?}: {all}");
        if code == 1 {
            assert!(
                out.stderr.contains(
                    "heph: -test.run \"^TestGone$\" matched no test in example.com/attached/par"
                ),
                "{args:?}: {}",
                out.stderr
            );
        }
    }
    Ok(())
}

// ---- test_debug and delve ----

/// The fixture's delve, as the go plugin's `dlv` option names it. It is a shim
/// like `hostbin`'s, which runs the `dlv` that devenv puts on `PATH`.
const DLV: &str = HOST_DLV;

/// The `attached` fixture with the go plugin's `dlv` option set to [`DLV`].
fn dlv_workspace() -> anyhow::Result<htestkit::Workspace> {
    make_workspace_with_dlv(fixture("attached")?)
}

/// Builds `target` and drops its result. A delve session needs this cold Go
/// build. Doing it first keeps it out of the session's timeout.
async fn prebuild(ws: &htestkit::Workspace, target: &Addr) -> anyhow::Result<()> {
    let rs = ws.engine.new_state();
    drop(
        ws.engine
            .clone()
            .result_addr(
                rs.clone(),
                target,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .with_context(|| format!("prebuild {}", target.format()))?,
    );
    drop(rs);
    Ok(())
}

/// The `//two` test binary of the debug tree that `:test_debug` runs.
fn two_debug_binary() -> Addr {
    addr(
        "two",
        "build_test",
        &[("debug", "1"), ("v", "host"), ("vp", "")],
    )
}

/// How long a delve session may take once what it runs is built.
const SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Whether `addr`, as an event names it, is the fixture's delve.
fn is_dlv(addr: &str) -> bool {
    let dlv = parse_addr(DLV).expect("DLV is an address");
    parse_addr(addr).is_ok_and(|a| a.name == dlv.name && a.package == dlv.package)
}

/// A `run` option as one string: an exec argv joined by spaces, or a bash line.
fn run_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::List(items)) => items
            .iter()
            .map(|i| match i {
                Value::String(s) => s.as_str(),
                other => panic!("run: not a string: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        other => panic!("run: {other:?}"),
    }
}

/// From the events in `rx`: the address of every result that started, and the
/// cache outcomes.
fn drain_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<BuildEvent>,
) -> (Vec<String>, Vec<(String, hcore::events::CacheOutcomeKind)>) {
    let (mut started, mut outcomes) = (Vec::new(), Vec::new());
    while let Ok(ev) = rx.try_recv() {
        match ev.kind {
            BuildEventKind::ResultStart { addr } => started.push(addr),
            BuildEventKind::CacheOutcome { addr, outcome, .. } => outcomes.push((addr, outcome)),
            _ => {}
        }
    }
    (started, outcomes)
}

/// `--endpoint debug=<port>`: the client's port, not the declared default.
fn bind_debug(port: u16) -> anyhow::Result<hplugin::driver::EndpointBinding> {
    Ok(hplugin::driver::EndpointBinding::new([(
        hplugin::provider::EndpointName::new("debug")?,
        std::num::NonZeroU16::new(port).context("a bound port is never 0")?,
    )]))
}

/// A free loopback port for delve to listen on.
fn free_port() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").context("bind a loopback port")?;
    Ok(listener.local_addr().context("the bound port")?.port())
}

/// One call to delve's JSON-RPC API (`--api-version=2`, Go's
/// `net/rpc/jsonrpc`): the request on one line, the reply on the next. A
/// reply's `id` must be the request's.
async fn dlv_call(
    conn: &mut tokio::io::BufStream<tokio::net::TcpStream>,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let req = serde_json::json!({"method": method, "params": [params], "id": id});
    conn.write_all(format!("{req}\n").as_bytes())
        .await
        .with_context(|| format!("{method}: send"))?;
    conn.flush()
        .await
        .with_context(|| format!("{method}: send"))?;
    let mut line = String::new();
    let n = conn
        .read_line(&mut line)
        .await
        .with_context(|| format!("{method}: read the reply"))?;
    anyhow::ensure!(n > 0, "{method}: delve closed the connection");
    let mut reply: serde_json::Value = serde_json::from_str(&line)
        .with_context(|| format!("{method}: reply {line:?} is not JSON"))?;
    anyhow::ensure!(
        reply.get("id") == Some(&serde_json::Value::from(id)),
        "{method}: reply to another request: {line:?}"
    );
    if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("{method}: {err}");
    }
    reply
        .get_mut("result")
        .map(serde_json::Value::take)
        .with_context(|| format!("{method}: no result in {line:?}"))
}

/// The fixture's dependency `calc`, whose `Sum` the debug session steps into.
const CALC_GO: &str = include_str!("../testdata/attached/calc/calc.go");

/// Whether delve reports the function of `frame` as optimized. It does when the
/// function's compile unit was not built with `-N -l`.
fn frame_optimized(frame: &serde_json::Value) -> Option<bool> {
    frame
        .pointer("/function/optimized")
        .and_then(serde_json::Value::as_bool)
}

/// With `goroutine` stopped in the test function, breaks inside a dependency
/// package, in `calc.Sum`. An optimized build inlines `calc.Sum` and does not
/// keep its local `total`.
///
/// The debug tree's binary must stop there, with `total` readable as `2`.
/// Neither that frame nor the standard library's `testing.tRunner` below it may
/// be optimized, because the debug tree compiles every package with `-N -l`.
async fn dlv_dependency_frame(
    conn: &mut tokio::io::BufStream<tokio::net::TcpStream>,
    goroutine: i64,
) -> anyhow::Result<()> {
    let line = CALC_GO
        .lines()
        .position(|l| l.contains("return total"))
        .context("calc.go has no `return total`")?
        + 1;
    let bp = dlv_call(
        conn,
        5,
        "RPCServer.CreateBreakpoint",
        serde_json::json!({"Breakpoint": {}, "LocExpr": format!("calc.go:{line}")}),
    )
    .await?;
    let bp_id = bp
        .pointer("/Breakpoint/id")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no breakpoint id in {bp}"))?;
    let state = dlv_call(
        conn,
        6,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    anyhow::ensure!(
        state
            .pointer("/State/currentThread/breakPoint/id")
            .and_then(serde_json::Value::as_i64)
            == Some(bp_id),
        "continue did not stop in calc.Sum: {state}"
    );
    let total = dlv_call(
        conn,
        7,
        "RPCServer.Eval",
        serde_json::json!({
            "Scope": {"GoroutineID": goroutine, "Frame": 0},
            "Expr": "total",
            "Cfg": null,
        }),
    )
    .await
    .context("reading `total` in calc.Sum")?;
    eprintln!(
        "calc.Sum's `total` under delve: {:?}",
        total.get("Variable")
    );
    anyhow::ensure!(
        total
            .pointer("/Variable/value")
            .and_then(serde_json::Value::as_str)
            == Some("2")
            && total
                .pointer("/Variable/unreadable")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty),
        "`total` does not read as 2: {total}"
    );
    let trace = dlv_call(
        conn,
        8,
        "RPCServer.Stacktrace",
        serde_json::json!({"Id": goroutine, "Depth": 20}),
    )
    .await?;
    let frames = trace
        .get("Locations")
        .and_then(serde_json::Value::as_array)
        .with_context(|| format!("no stack trace: {trace}"))?;
    let frame = |name: &str| {
        frames.iter().find(|f| {
            f.pointer("/function/name")
                .and_then(serde_json::Value::as_str)
                == Some(name)
        })
    };
    for name in ["example.com/attached/calc.Sum", "testing.tRunner"] {
        let f = frame(name).with_context(|| format!("no {name} frame: {trace}"))?;
        eprintln!("{name} frame: optimized={:?}", frame_optimized(f));
        anyhow::ensure!(
            frame_optimized(f) == Some(false),
            "{name} was built optimized: {f}"
        );
    }
    // Clear it, so the run continues to its exit.
    dlv_call(
        conn,
        9,
        "RPCServer.ClearBreakpoint",
        serde_json::json!({"Id": bp_id}),
    )
    .await?;
    Ok(())
}

/// A connection to the headless delve on `port`, retried until delve accepts
/// it. The run builds delve first, so the port opens late. A probe does not
/// disturb delve, so connecting is the readiness check.
///
/// The caller limits the wait and also watches the run. If the run ends first,
/// delve never listened.
async fn dlv_connect(port: u16) -> tokio::io::BufStream<tokio::net::TcpStream> {
    loop {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Ok(stream) => break tokio::io::BufStream::new(stream),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
        }
    }
}

/// The fixture's `two` test file, whose `TestA` the breakpoint test stops in.
const TWO_TEST_GO: &str = include_str!("../testdata/attached/two/two_test.go");

/// Attaches to the headless delve on `port` as an editor opened on `ws_root`
/// does. The `relative` source-map entry, `""` to the workspace root, becomes a
/// substitute-path rule. The breakpoint on `rel:line` uses the absolute path
/// under `ws_root`, because that is the path the editor knows.
///
/// Continues to the breakpoint, which must be hit at that file and line. Then
/// runs the test process to its exit and detaches. Returns the process's exit
/// status.
///
/// delve's JSON-RPC server applies the rule itself. `CreateBreakpoint` takes
/// `SubstitutePathRules`, pairs of (prefix in the binary, prefix on the
/// client), in the same direction as the terminal's `config substitute-path`.
/// An empty first prefix matches every relative path that the binary names, and
/// `-trimpath=<sandbox ws>` leaves only relative paths for workspace files. So
/// the client sends the editor's path and the rule, and translates nothing.
async fn dlv_breakpoint_session(
    port: u16,
    ws_root: &Path,
    rel: &str,
    line: usize,
) -> anyhow::Result<i64> {
    let mut conn = dlv_connect(port).await;
    let abs = ws_root.join(rel);
    let abs = abs.to_str().context("the workspace path is not UTF-8")?;
    let loc = format!("{abs}:{line}");
    // First prove that the rule is needed. Without it, delve cannot find the
    // editor's absolute path, because the binary names the file relative to the
    // workspace. delve then refuses the breakpoint, or keeps it pending with no
    // address and no file. The test clears a pending one, so that the hit below
    // can only come from the second breakpoint.
    match dlv_call(
        &mut conn,
        1,
        "RPCServer.CreateBreakpoint",
        serde_json::json!({"Breakpoint": {}, "LocExpr": loc}),
    )
    .await
    {
        Err(refused) => eprintln!("without the rule, delve refuses {loc}: {refused:#}"),
        Ok(pending) => {
            let bp = pending
                .get("Breakpoint")
                .with_context(|| format!("no breakpoint in {pending}"))?;
            anyhow::ensure!(
                bp.get("addrs")
                    .and_then(serde_json::Value::as_array)
                    .is_none_or(Vec::is_empty)
                    && bp.get("file").and_then(serde_json::Value::as_str) == Some(""),
                "{loc} bound without a substitute-path rule, so the binary names files by \
                 absolute path: {pending}"
            );
            let id = bp
                .get("id")
                .and_then(serde_json::Value::as_i64)
                .with_context(|| format!("no breakpoint id in {pending}"))?;
            dlv_call(
                &mut conn,
                10,
                "RPCServer.ClearBreakpoint",
                serde_json::json!({"Id": id}),
            )
            .await?;
        }
    }
    let ws = ws_root
        .to_str()
        .context("the workspace path is not UTF-8")?;
    let bp = dlv_call(
        &mut conn,
        2,
        "RPCServer.CreateBreakpoint",
        serde_json::json!({
            "Breakpoint": {},
            "LocExpr": loc,
            "SubstitutePathRules": [["", ws]],
        }),
    )
    .await
    .context("delve refused the empty-prefix substitute-path rule")?;
    let bp_id = bp
        .pointer("/Breakpoint/id")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no breakpoint id in {bp}"))?;
    // delve reports the file as the binary names it: workspace-relative.
    anyhow::ensure!(
        bp.pointer("/Breakpoint/addrs")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty())
            && bp
                .pointer("/Breakpoint/file")
                .and_then(serde_json::Value::as_str)
                == Some(rel)
            && bp
                .pointer("/Breakpoint/line")
                .and_then(serde_json::Value::as_i64)
                == i64::try_from(line).ok(),
        "the breakpoint bound somewhere other than {rel}:{line}: {bp}"
    );
    let state = dlv_call(
        &mut conn,
        3,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    let thread = state
        .pointer("/State/currentThread")
        .with_context(|| format!("continue stopped nowhere: {state}"))?;
    anyhow::ensure!(
        thread
            .pointer("/breakPoint/id")
            .and_then(serde_json::Value::as_i64)
            == Some(bp_id)
            && thread.get("file").and_then(serde_json::Value::as_str) == Some(rel)
            && thread.get("line").and_then(serde_json::Value::as_i64) == i64::try_from(line).ok(),
        "continue did not stop at {rel}:{line}: {state}"
    );
    let state = dlv_call(
        &mut conn,
        4,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    anyhow::ensure!(
        state.pointer("/State/exited") == Some(&serde_json::Value::Bool(true)),
        "continue did not run the test process to its exit: {state}"
    );
    let status = state
        .pointer("/State/exitStatus")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no exit status in {state}"))?;
    // See `dlv_session`: delve may close before it replies to the detach.
    let _detached = dlv_call(
        &mut conn,
        5,
        "RPCServer.Detach",
        serde_json::json!({"Kill": true}),
    )
    .await;
    Ok(status)
}

/// Attaches to the headless delve on `port` as an editor does, once it listens.
/// Breaks on the test function `func` (`<import path>.<name>`), continues to it,
/// and checks that the stack trace has it on top with its source line. Then
/// continues the test process until it exits, and detaches, which ends delve.
/// Returns the process's exit status.
async fn dlv_session(port: u16, func: &str) -> anyhow::Result<i64> {
    let mut conn = dlv_connect(port).await;
    // delve must answer, and hold the process at its entry.
    let state = dlv_call(&mut conn, 1, "RPCServer.State", serde_json::json!({})).await?;
    anyhow::ensure!(
        state.pointer("/State/exited") != Some(&serde_json::Value::Bool(true)),
        "the test process exited before anyone continued it: {state}"
    );
    // A hit on the test function proves that delve can read the binary's
    // symbols and stop the process.
    let bp = dlv_call(
        &mut conn,
        2,
        "RPCServer.CreateBreakpoint",
        serde_json::json!({"Breakpoint": {"functionName": func}}),
    )
    .await?;
    let bp_id = bp
        .pointer("/Breakpoint/id")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no breakpoint id in {bp}"))?;
    let state = dlv_call(
        &mut conn,
        3,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    let thread = state
        .pointer("/State/currentThread")
        .with_context(|| format!("continue stopped nowhere: {state}"))?;
    anyhow::ensure!(
        thread
            .pointer("/breakPoint/id")
            .and_then(serde_json::Value::as_i64)
            == Some(bp_id),
        "continue did not stop at the breakpoint on {func}: {state}"
    );
    let goroutine = thread
        .get("goroutineID")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no goroutine in {state}"))?;
    let trace = dlv_call(
        &mut conn,
        4,
        "RPCServer.Stacktrace",
        serde_json::json!({"Id": goroutine, "Depth": 10}),
    )
    .await?;
    let top = trace
        .pointer("/Locations/0")
        .with_context(|| format!("an empty stack trace: {trace}"))?;
    anyhow::ensure!(
        top.pointer("/function/name")
            .and_then(serde_json::Value::as_str)
            == Some(func)
            && top
                .get("file")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|f| f.ends_with("_test.go"))
            && top
                .get("line")
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|l| l > 0),
        "the stack trace does not start in {func} with a source line: {trace}"
    );
    dlv_dependency_frame(&mut conn, goroutine).await?;
    // Run it to its exit, so the tests the filter selected run and record.
    // delve answers a `continue` that ends in the exit with the exited state.
    let state = dlv_call(
        &mut conn,
        10,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    anyhow::ensure!(
        state.pointer("/State/exited") == Some(&serde_json::Value::Bool(true)),
        "continue did not run the test process to its exit: {state}"
    );
    let status = state
        .pointer("/State/exitStatus")
        .and_then(serde_json::Value::as_i64)
        .with_context(|| format!("no exit status in {state}"))?;
    // The server stops on detach and may close the connection before it
    // replies, so the reply is ignored. The invoke reports that delve exits.
    let _detached = dlv_call(
        &mut conn,
        11,
        "RPCServer.Detach",
        serde_json::json!({"Kill": true}),
    )
    .await;
    Ok(status)
}

/// The reason why delve cannot debug on this Mac, or `None` if it can. delve
/// attaches through Xcode's `debugserver`. That waits for an authorization
/// prompt when developer mode is off, and is absent without the Command Line
/// Tools or Xcode. If `DevToolsSecurity` cannot be asked, the Mac counts as
/// authorized.
#[cfg(target_os = "macos")]
fn debugserver_unusable() -> Option<String> {
    let disabled = std::process::Command::new("DevToolsSecurity")
        .arg("-status")
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout).contains("disabled")
                || String::from_utf8_lossy(&out.stderr).contains("disabled")
        });
    if disabled {
        return Some(
            "debugging is not authorized on this Mac (`DevToolsSecurity -status` says \
             disabled), so delve's debugserver would wait for a prompt; run \
             `sudo DevToolsSecurity -enable` to run it"
                .to_string(),
        );
    }
    // The debug entrypoint's launcher looks in the same places: the developer
    // directory that `xcode-select` selects, then the Command Line Tools.
    // `DEVELOPER_DIR` is removed first, because a devenv shell points it at
    // nix's SDK, which has no debugserver.
    let mut candidates = vec![PathBuf::from(
        "/Library/Developer/CommandLineTools/Library/PrivateFrameworks/LLDB.framework/Versions/A/Resources/debugserver",
    )];
    if let Ok(out) = std::process::Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .env_remove("DEVELOPER_DIR")
        .output()
        && out.status.success()
    {
        let dev = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        candidates
            .push(dev.join("../SharedFrameworks/LLDB.framework/Versions/A/Resources/debugserver"));
        candidates.push(
            dev.join("Library/PrivateFrameworks/LLDB.framework/Versions/A/Resources/debugserver"),
        );
    }
    if candidates.iter().any(|p| p.is_file()) {
        None
    } else {
        Some(format!(
            "no debugserver on this Mac (looked at {candidates:?})"
        ))
    }
}

// Resolving the `test_debug` family, running `:test` and invoking `:test_run`
// never build delve, nor anything of the debug tree.
// `go_debug_run_listens_on_client_port` tests that running `:test_debug` does
// build delve.
//
// This test, the next one and that one are separate on purpose. The ordinary
// test binary and the debug tree are each a cold Go build that takes minutes on
// a CI runner. Together with a delve session, they take longer than the 10
// minutes after which nextest kills a test.
#[tokio::test(flavor = "multi_thread")]
async fn go_test_run_builds_neither_delve_nor_the_debug_tree() -> anyhow::Result<()> {
    require_go!();
    let ws = dlv_workspace()?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // The debug run names delve. The test does not check whether delve itself is
    // listed, because plugin-go does not decide that.
    let addrs = listed(&ws).await?;
    assert!(
        families_in(&addrs, "two").contains("test_debug"),
        "not vacuous: the package has a test_debug: {addrs:?}"
    );
    let debug = must_resolve(&ws, &host("two", "test_debug")).await?;
    let run = run_text(debug.config.get("run"));
    assert!(run.contains(&format!("${{src:{DLV}}}")), "{run}");

    // `:test`, then `:test_run`: the test binary builds, delve does not.
    let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
    // Run by address, not by a matcher. A matcher selects only listed targets,
    // and the debug tree's targets are never listed, so it would build nothing
    // and pass.
    let started_at = std::time::Instant::now();
    drop(
        ws.engine
            .clone()
            .result_addr(
                rs.clone(),
                &host("two", "test"),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?,
    );
    drop(rs);
    eprintln!("ordinary `:test`, cold: {:?}", started_at.elapsed());
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;
    let out = out_dir(tmp.path(), "run")?;
    let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
    let exit = invoke_in(
        &ws,
        rs,
        addr("two", "test_run", &[("test", "TestA"), ("v", "host")]),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ran(&out), ["TestA"]);
    let (started, _) = drain_events(&mut rx);
    assert!(
        started.iter().any(|a| a.contains(":build_test")),
        "not vacuous: the test binary was built: {started:?}"
    );
    assert!(!started.iter().any(|a| is_dlv(a)), "{started:?}");
    // Neither built anything of the debug tree.
    assert!(
        !started.iter().any(|a| a.contains("debug=1")),
        "{started:?}"
    );
    Ok(())
}

// The first debug binary of a variant builds the debug tree, the standard
// library included. The debug binary of a second package reuses its archives.
#[tokio::test(flavor = "multi_thread")]
async fn go_debug_tree_is_built_once_per_variant() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("attached")?)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let debug_args = [("debug", "1"), ("v", "host"), ("vp", "")];
    let debug_build = async |pkg: &str| -> anyhow::Result<std::time::Duration> {
        let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
        let started_at = std::time::Instant::now();
        drop(
            ws.engine
                .clone()
                .result_addr(
                    rs.clone(),
                    &addr(pkg, "build_test", &debug_args),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await?,
        );
        drop(rs);
        Ok(started_at.elapsed())
    };
    let first = debug_build("two").await?;
    let (_, outcomes) = drain_events(&mut rx);
    let std_install = |(a, o): &(String, hcore::events::CacheOutcomeKind)| {
        (a.contains("@heph/go/std:install") && a.contains("debug=1")).then_some(*o)
    };
    assert!(
        outcomes
            .iter()
            .any(|o| std_install(o) == Some(hcore::events::CacheOutcomeKind::Miss)),
        "the first debug binary builds the debug std: {outcomes:?}"
    );
    let second = debug_build("pre").await?;
    let (_, outcomes) = drain_events(&mut rx);
    assert!(
        !outcomes
            .iter()
            .any(|o| std_install(o) == Some(hcore::events::CacheOutcomeKind::Miss)),
        "a second debug binary in the variant rebuilt the debug std: {outcomes:?}"
    );
    eprintln!("debug tree, first binary (//two): {first:?}; second binary (//pre): {second:?}");
    Ok(())
}

// `heph run :test_debug --endpoint debug=P --invocation x`: delve listens on
// the client's port P, not on the declared 2345. When an editor attaches and
// continues, only `TestA` runs. Detaching ends the run with exit 0.
//
// This run must also build delve.
// `go_test_run_builds_neither_delve_nor_the_debug_tree` tests that the other
// runs do not.
#[tokio::test(flavor = "multi_thread")]
async fn go_debug_run_listens_on_client_port() -> anyhow::Result<()> {
    require_go!();
    let ws = dlv_workspace()?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;

    // On a Mac whose debugserver cannot run, the debug session waits on a prompt
    // instead of failing. So the test skips the session there. Linux CI runs it.
    #[cfg(target_os = "macos")]
    if let Some(why) = debugserver_unusable() {
        eprintln!("skipping the delve session: {why}");
        return Ok(());
    }

    // Build the debug tree first, so that the session's timeout does not count
    // it. Do not build delve here: the test checks that the run builds it.
    prebuild(&ws, &two_debug_binary()).await?;

    // `--endpoint debug=<port>`: the client's port, not the default.
    let port = free_port()?;
    let out = out_dir(tmp.path(), "debug")?;
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let target = addr("two", "test_debug", &[("test", "TestA"), ("v", "host")]);
    let binding = bind_debug(port)?;
    let env = [(TEST_OUT, out.as_path())];
    let invocation = InvocationId::new("x")?;
    let attach = async {
        let session = invoke_bound(&ws, rs, target, &env, binding, Some(invocation));
        tokio::pin!(session);
        let status = tokio::select! {
            exit = &mut session => anyhow::bail!("test_debug ended before delve listened: {exit:?}"),
            status = dlv_session(port, "example.com/attached/two.TestA") => status?,
        };
        anyhow::Ok((status, session.await?))
    };
    let (status, exit) = tokio::time::timeout(SESSION_TIMEOUT, attach)
        .await
        .context("the delve session hung")??;
    assert_eq!(status, 0, "the test process under delve");
    assert_eq!(exit, Exit::Code(0), "delve's own exit");
    // The filter reached the test binary through delve: `TestA` ran, `TestAB`
    // did not.
    assert_eq!(ran(&out), ["TestA"]);

    let (started, outcomes) = drain_events(&mut rx);
    assert!(started.iter().any(|a| is_dlv(a)), "{started:?}");
    assert!(
        outcomes
            .iter()
            .any(|(a, o)| is_dlv(a) && *o == hcore::events::CacheOutcomeKind::Miss),
        "delve was built by this run: {outcomes:?}"
    );
    Ok(())
}

// With the go plugin's `dlv` option unset, `test_debug` is still listed, still
// resolves with its meta, and still gets its row in `heph inspect file`. Only
// running it fails, with exit 1. The run prints a message that names the
// option, and builds neither delve nor the debug tree first. Unit tests of
// plugin-go check the text of the message and that it goes to stderr.
#[tokio::test(flavor = "multi_thread")]
async fn go_debug_without_dlv_resolves_and_fails_to_run() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("attached")?)?;
    for pkg in ["two", "pre"] {
        let addrs = listed(&ws).await?;
        assert!(families_in(&addrs, pkg).contains("test_debug"), "{pkg}");
        let spec = must_resolve(&ws, &host(pkg, "test_debug")).await?;
        // Nothing serves a debugger, so no endpoint is declared. A client then
        // offers the row as a plain run, never as a Debug attach.
        assert!(
            meta(&spec).endpoints.is_empty(),
            "{pkg}: {:?}",
            meta(&spec).endpoints
        );
        let run = run_text(spec.config.get("run"));
        assert!(!run.contains("${src:"), "{pkg}: {run}");
        assert!(
            !spec.config.contains_key("deps"),
            "{pkg}: {:?}",
            spec.config
        );
        let env = string_map(spec.config.get("env"));
        let message = env.get("HEPH_GO_DLV_UNSET").map(String::as_str);
        assert!(
            message.is_some_and(|m| m.contains("`dlv` option") && m.contains("dlv: \"//")),
            "{pkg}: {env:?}"
        );
    }

    // `heph inspect file two/two_test.go` keeps the Debug row on TestA.
    let line = two_test_line("TestA")?;
    let found = Arc::clone(&ws.engine)
        .file_targets(ws.engine.new_state(), "two/two_test.go", None, None, false)
        .await?;
    assert!(
        found.rows.iter().any(|r| r.at.line() == Some(line)
            && r.addr.name == "test_debug"
            && r.addr.args.get("v").map(String::as_str) == Some("host")),
        "{:#?}",
        found
            .rows
            .iter()
            .map(|r| r.addr.format())
            .collect::<Vec<_>>()
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let exit = invoke_in(
        &ws,
        rs,
        addr("two", "test_debug", &[("test", "TestA"), ("v", "host")]),
        &[],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1));
    let (started, _) = drain_events(&mut rx);
    assert!(
        !started
            .iter()
            .any(|a| a.contains("build_test") || is_dlv(a)),
        "{started:?}"
    );
    Ok(())
}

/// A test added to the workspace's copy of `two`. It writes its own stack trace
/// into the directory that `$HEPH_TEST_OUT` names, then fails. `debug.Stack`
/// returns the same traceback that a panic prints. Its file names come from the
/// binary's line table, so they are the ones that the compiler wrote.
const STACK_TEST_GO: &str = r#"package two

import (
	"os"
	"path/filepath"
	"runtime/debug"
	"testing"
)

func TestStack(t *testing.T) {
	stack := filepath.Join(os.Getenv("HEPH_TEST_OUT"), "stack")
	if err := os.WriteFile(stack, debug.Stack(), 0o644); err != nil {
		t.Fatalf("write: %v", err)
	}
	t.Fatal("fails on purpose")
}
"#;

// The stack trace of a failing test names its file relative to the workspace,
// `two/stack_test.go`, and names no sandbox path. plugin-go compiles with
// `-trimpath=<sandbox ws>`. So a binary from the cache has the same paths on
// every host, and an editor needs only the `relative` source-map entry.
#[tokio::test(flavor = "multi_thread")]
async fn go_debug_info_is_workspace_relative() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    let test_file = dir.path().join("two/stack_test.go");
    std::fs::write(&test_file, STACK_TEST_GO)
        .with_context(|| format!("write {}", test_file.display()))?;
    let ws = make_workspace(dir)?;
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;
    let out = out_dir(tmp.path(), "stack")?;
    let exit = invoke(
        &ws,
        addr("two", "test_run", &[("test", "TestStack"), ("v", "host")]),
        &[(TEST_OUT, &out)],
    )
    .await?;
    assert_eq!(exit, Exit::Code(1), "TestStack fails");
    let stack = std::fs::read_to_string(out.join("stack")).context("TestStack's stack")?;
    // A frame's location line is `\t<file>:<line> +0x<pc>`.
    let frames: Vec<&str> = stack
        .lines()
        .filter(|l| l.contains("stack_test.go:"))
        .collect();
    assert!(
        !frames.is_empty(),
        "not vacuous: the trace has the test's frame:\n{stack}"
    );
    for frame in &frames {
        assert!(
            frame.starts_with("\ttwo/stack_test.go:"),
            "the test's frame is not workspace-relative: {frame:?}\n{stack}"
        );
    }
    // No frame, the test's or another's, names a path under the workspace or
    // the home where its sandboxes live.
    let home = ws.engine.home.as_path();
    for root in [ws.dir.path(), home] {
        let canonical = std::fs::canonicalize(root)
            .with_context(|| format!("canonicalize {}", root.display()))?;
        for root in [root, canonical.as_path()] {
            let root = root.to_str().context("a root is not UTF-8")?;
            assert!(
                !stack.contains(root),
                "the trace names a path under {root}:\n{stack}"
            );
        }
    }
    Ok(())
}

// An editor attaches with the `relative` source-map entry from `--prepare`. It
// sets a breakpoint on `two/two_test.go` by the absolute path in its workspace,
// over delve's JSON-RPC, with a rule from `""` to the workspace root. delve
// must accept the empty prefix, bind the breakpoint at the workspace-relative
// file that the binary names, and hit it. Without the rule, the same path does
// not bind. Then the test process runs to its exit 0.
#[tokio::test(flavor = "multi_thread")]
async fn go_debug_breakpoint_binds_workspace_file() -> anyhow::Result<()> {
    require_go!();
    // On a Mac whose debugserver cannot run, the session would wait on a prompt,
    // so the test skips it. Linux CI runs it.
    #[cfg(target_os = "macos")]
    if let Some(why) = debugserver_unusable() {
        eprintln!("skipping the delve session: {why}");
        return Ok(());
    }
    let ws = dlv_workspace()?;
    let line = TWO_TEST_GO
        .lines()
        .position(|l| l.contains(r#"record(t, "TestA")"#))
        .context("two_test.go has no `record(t, \"TestA\")`")?
        + 1;
    // The debug tree is a cold build that takes minutes on a CI runner. Build it
    // first, so that the timeout below covers only the session.
    prebuild(&ws, &two_debug_binary()).await?;
    let port = free_port()?;
    let tmp = tempfile::tempdir().context("tempdir for the outputs")?;
    let out = out_dir(tmp.path(), "debug")?;
    let target = addr("two", "test_debug", &[("test", "TestA"), ("v", "host")]);
    let env = [(TEST_OUT, out.as_path())];
    let attach = async {
        let session = invoke_bound(
            &ws,
            ws.engine.new_state(),
            target,
            &env,
            bind_debug(port)?,
            None,
        );
        tokio::pin!(session);
        let status = tokio::select! {
            exit = &mut session => anyhow::bail!("test_debug ended before delve listened: {exit:?}"),
            status = dlv_breakpoint_session(port, ws.dir.path(), "two/two_test.go", line) => status?,
        };
        anyhow::Ok((status, session.await?))
    };
    let (status, exit) = tokio::time::timeout(SESSION_TIMEOUT, attach)
        .await
        .context("the delve session hung")??;
    assert_eq!(status, 0, "the test process under delve");
    assert_eq!(exit, Exit::Code(0), "delve's own exit");
    assert_eq!(ran(&out), ["TestA"]);
    Ok(())
}
