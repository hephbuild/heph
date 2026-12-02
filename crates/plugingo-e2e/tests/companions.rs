#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! plugin-go's source annotations and IDE companions, end to end: the
//! `heph.source` entry on `test`/`xtest`, and the four entrypoints
//! (`test_run`, `test_debug`, `xtest_run`, `xtest_debug`) a package with tests
//! gets beside them — what they declare, when they are declared, and what
//! running one does.
//!
//! An entrypoint runs on the caller's own fds, so the fixture's tests write
//! what they saw to the file `$HEPH_TEST_OUT` names (`testdata/companions`).

mod common;

use common::{
    artifact_bytes, fixture, make_workspace, make_workspace_go_first,
    make_workspace_host_under_runner, require_go,
};
use futures::TryStreamExt;
use hcore::hmemoizer::downcast_chain_ref;
use hcore::htvalue::Value;
use hcore::process::Exit;
use heph::engine::invoke::EntrypointNotBuildable;
use heph::engine::spec::EngineTargetSpec;
use heph::engine::{Discovery, Gaps, InvokeOutcome, InvokeRequest, OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

/// The companions plugin-go declares beside a package's tests.
const COMPANIONS: [&str; 4] = ["test_run", "test_debug", "xtest_run", "xtest_debug"];

/// The caller's variable naming the file the fixture's tests record to.
const TEST_OUT: &str = "HEPH_TEST_OUT";

/// The `heph.source` entry of a resolved spec, if it has one.
fn source(spec: &EngineTargetSpec) -> Option<&HashMap<String, Value>> {
    match spec.annotations.get("heph.source") {
        Some(Value::Map(m)) => Some(m),
        Some(other) => panic!("{}: heph.source is not a map: {other:?}", spec.addr),
        None => None,
    }
}

/// A list-of-strings value, as strings.
fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::List(items)) => items
            .iter()
            .map(|i| match i {
                Value::String(s) => s.clone(),
                other => panic!("not a string: {other:?}"),
            })
            .collect(),
        None => Vec::new(),
        Some(other) => panic!("not a list: {other:?}"),
    }
}

/// A map-of-strings value, sorted.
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

/// The addrs a whole-workspace walk lists, unresolved: what `heph query //...`
/// prints, and a listed name's every variant.
async fn listed(ws: &htestkit::Workspace, pkg: &str) -> anyhow::Result<Vec<Addr>> {
    ws.engine
        .clone()
        .query(
            ws.engine.new_state(),
            &Matcher::PackagePrefix(PkgBuf::from(pkg)),
            Discovery::Complete,
        )
        .try_collect()
        .await
}

/// The spec `addr` resolves to, or `None` when no provider declares it.
async fn resolve(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<Option<Arc<EngineTargetSpec>>> {
    let addr = parse_addr(addr)?;
    let spec = ws
        .engine
        .clone()
        .get_spec(ws.engine.new_state(), &addr)
        .await;
    heph::engine::query::skip_unresolvable(&addr, spec)
}

/// Run the entrypoint `addr` with `args`, as `heph run <addr> -- <args>` from
/// the workspace root with a caller environment of `PATH`, `$HEPH_TEST_OUT`
/// and `extra`.
async fn invoke(
    ws: &htestkit::Workspace,
    addr: &str,
    args: &[&str],
    out: &Path,
    extra: &[(&str, &str)],
) -> anyhow::Result<Exit> {
    invoke_in(ws, ws.engine.new_state(), addr, args, out, extra).await
}

/// [`invoke`], in the request state `rs`.
async fn invoke_in(
    ws: &htestkit::Workspace,
    rs: Arc<heph::engine::request_state::RequestState>,
    addr: &str,
    args: &[&str],
    out: &Path,
    extra: &[(&str, &str)],
) -> anyhow::Result<Exit> {
    let mut env: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        (TEST_OUT.into(), out.as_os_str().to_owned()),
    ];
    env.extend(
        extra
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );
    let req = InvokeRequest::new(parse_addr(addr)?, ws.dir.path(), env)
        .with_args(args.iter().map(OsString::from).collect());
    match Arc::clone(&ws.engine).invoke(rs, req).await? {
        InvokeOutcome::Exited(exit) => Ok(exit),
        InvokeOutcome::Failed(e) => Err(e.context(format!("invoking {addr}"))),
        other => anyhow::bail!("invoking {addr}: unexpected outcome {other:?}"),
    }
}

/// The per-test button's args of the companion `addr`, as an editor renders
/// them for `symbol`, on `port` when the row asks for one.
async fn symbol_row(
    ws: &htestkit::Workspace,
    addr: &str,
    symbol: &str,
    port: Option<u16>,
) -> anyhow::Result<Vec<String>> {
    let spec = resolve(ws, addr)
        .await?
        .ok_or_else(|| anyhow::anyhow!("{addr} does not resolve"))?;
    let symbols = match source(&spec).and_then(|s| s.get("symbols")) {
        Some(Value::Map(m)) => m,
        other => panic!("{addr}: symbols is {other:?}"),
    };
    let port = port.map(|p| p.to_string()).unwrap_or_default();
    Ok(strings(symbols.get("args"))
        .iter()
        .map(|a| a.replace("{symbol}", symbol).replace("{port}", &port))
        .collect())
}

/// The lines the fixture's tests recorded, or none when nothing ran.
fn recorded(out: &Path) -> Vec<String> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

// `test` and `xtest` carry `heph.source` naming `TestGoFiles` /
// `XTestGoFiles`; the race runs carry none; the companions carry `ide`, never
// `test`, and an entry of their own over the same files.
#[tokio::test]
async fn go_test_targets_are_annotated() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;

    for (name, files) in [("test", ["pay_test.go"]), ("xtest", ["pay_ext_test.go"])] {
        let addr = format!("//pay:{name}@v=host");
        let spec = resolve(&ws, &addr)
            .await?
            .unwrap_or_else(|| panic!("{addr} does not resolve"));
        let src = source(&spec).unwrap_or_else(|| panic!("{addr}: no heph.source"));
        assert_eq!(
            src.get("action"),
            Some(&Value::String("test".into())),
            "{addr}"
        );
        assert_eq!(strings(src.get("files")), files, "{addr}");
        assert!(
            spec.labels.iter().any(|l| l == "test"),
            "{addr}: {:?}",
            spec.labels
        );
    }

    for name in ["test_race", "xtest_race"] {
        let addr = format!("//pay:{name}@v=host");
        let spec = resolve(&ws, &addr)
            .await?
            .unwrap_or_else(|| panic!("{addr} does not resolve"));
        assert!(
            spec.annotations.is_empty(),
            "{addr}: a race run carries no annotation: {:?}",
            spec.annotations
        );
    }

    for name in COMPANIONS {
        let addr = format!("//pay:{name}@v=host");
        let spec = resolve(&ws, &addr)
            .await?
            .unwrap_or_else(|| panic!("{addr} does not resolve"));
        assert_eq!(spec.labels, vec!["ide".to_string()], "{addr}");
        let src = source(&spec).unwrap_or_else(|| panic!("{addr}: no heph.source"));
        let want = if name.starts_with("xtest") {
            "pay_ext_test.go"
        } else {
            "pay_test.go"
        };
        assert_eq!(strings(src.get("files")), [want], "{addr}");
        let action = if name.ends_with("_debug") {
            "debug"
        } else {
            "test"
        };
        assert_eq!(
            src.get("action"),
            Some(&Value::String(action.into())),
            "{addr}"
        );
    }
    Ok(())
}

// The companions carry `:test`'s data deps and its `env` with `runtime_env`
// laid over it, and neither `pass_env` nor `runtime_pass_env`; they declare and
// run as entrypoints, a test reading a `pass_env` variable sees the caller's;
// under `pre_run` they are bash scripts that run it (D17).
#[tokio::test]
async fn go_companions_copy_test_inputs() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;

    let test = resolve(&ws, "//pay:test@v=host")
        .await?
        .ok_or_else(|| anyhow::anyhow!("//pay:test does not resolve"))?;
    let deps = |spec: &EngineTargetSpec| match spec.config.get("deps") {
        Some(Value::Map(m)) => strings(m.get("data")),
        other => panic!("{}: deps is {other:?}", spec.addr),
    };
    let test_data = deps(&test);
    assert_eq!(test_data.len(), 1, "{test_data:?}");
    let mut want_env = string_map(test.config.get("env"));
    want_env.extend(string_map(test.config.get("runtime_env")));
    assert_eq!(
        want_env,
        BTreeMap::from([
            ("FROM_ENV".to_string(), "env".to_string()),
            ("FROM_RUNTIME_ENV".to_string(), "runtime_env".to_string()),
        ]),
        "the fixture's test state"
    );
    // Not vacuous: `:test` has what the companions must drop.
    assert!(test.config.contains_key("pass_env"));
    assert!(test.config.contains_key("runtime_pass_env"));

    for name in COMPANIONS {
        let addr = format!("//pay:{name}@v=host");
        let spec = resolve(&ws, &addr)
            .await?
            .unwrap_or_else(|| panic!("{addr} does not resolve"));
        assert_eq!(spec.driver, "exec", "{addr}");
        assert_eq!(deps(&spec), test_data, "{addr}: data deps");
        assert_eq!(string_map(spec.config.get("env")), want_env, "{addr}: env");
        for refused in [
            "pass_env",
            "runtime_pass_env",
            "runtime_env",
            "out",
            "runner",
        ] {
            assert!(
                !spec.config.contains_key(refused),
                "{addr} carries {refused}"
            );
        }
    }

    // Declared without the entrypoint refusal, and the run sees every input:
    // `env`, `runtime_env`, the data dep, and the caller's `pass_env` variable.
    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("out");
    let exit = invoke(
        &ws,
        "//pay:test_run@v=host",
        &["-test.run", "^TestInputs$"],
        &out,
        &[("COMPANION_PASS", "from-caller")],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(
        recorded(&out),
        ["inputs env=env runtime_env=runtime_env pass_env=from-caller data=payload"]
    );

    // `pre_run`: bash companions that run it, then the binary with the
    // caller's args (`"$@"`).
    for name in COMPANIONS {
        let addr = format!("//pre:{name}@v=host");
        if let Some(spec) = resolve(&ws, &addr).await? {
            assert_eq!(spec.driver, "bash", "{addr}");
        } else {
            assert!(name.starts_with("xtest"), "{addr} does not resolve");
        }
    }
    let out = tmp.path().join("pre");
    let exit = invoke(
        &ws,
        "//pre:test_run@v=host",
        &["-test.run", "^TestPre$"],
        &out,
        &[],
    )
    .await?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(recorded(&out), ["TestPre pre_run=yes"]);
    assert!(
        !tmp.path().join("pre.other").exists(),
        "the caller's -test.run never reached the binary: TestPreOther ran"
    );
    Ok(())
}

// A package whose tests run under a runner — its `test.runner`, or the
// plugin's `runner` — gets an annotated `:test` and no companion (D17);
// `test.runner = "local"` opts back out of the plugin's.
#[tokio::test]
async fn go_no_companions_under_runner() -> anyhow::Result<()> {
    require_go!();
    let companions_of = |addrs: &[Addr], pkg: &str| -> BTreeSet<String> {
        addrs
            .iter()
            .filter(|a| a.package.as_str() == pkg && COMPANIONS.contains(&a.name.as_str()))
            .map(|a| a.name.clone())
            .collect()
    };
    let all = BTreeSet::from(COMPANIONS.map(str::to_string));

    // `test.runner` on one package: it loses its companions, the other keeps
    // them. Nothing here runs under the runner, so it need not exist.
    let dir = fixture("companions")?;
    std::fs::write(
        dir.path().join("pre").join("BUILD"),
        r#"provider_state(provider = "go", test = {"runner": "//:runner"})"#,
    )?;
    let ws = make_workspace(dir)?;
    let addrs = listed(&ws, "").await?;
    assert_eq!(companions_of(&addrs, "pre"), BTreeSet::new(), "{addrs:?}");
    assert_eq!(companions_of(&addrs, "pay"), all, "{addrs:?}");
    assert!(resolve(&ws, "//pre:test_run@v=host").await?.is_none());
    let test = resolve(&ws, "//pre:test@v=host")
        .await?
        .ok_or_else(|| anyhow::anyhow!("//pre:test does not resolve"))?;
    assert_eq!(
        test.config.get("runner"),
        Some(&Value::String("//:runner".into()))
    );
    assert!(source(&test).is_some(), "{:?}", test.annotations);

    // The plugin's `runner`: every package loses them, but one whose tests say
    // `runner = "local"`. Resolving a companion stops before `go list`, which
    // would run under the runner.
    let dir = fixture("companions")?;
    std::fs::write(
        dir.path().join("pre").join("BUILD"),
        r#"provider_state(provider = "go", test = {"runner": "local"})"#,
    )?;
    let ws = make_workspace_host_under_runner(dir, "//:runner")?;
    let addrs = listed(&ws, "").await?;
    assert_eq!(companions_of(&addrs, "pay"), BTreeSet::new(), "{addrs:?}");
    assert_eq!(companions_of(&addrs, "pre"), all, "{addrs:?}");
    assert!(resolve(&ws, "//pay:test_run@v=host").await?.is_none());
    Ok(())
}

// A `test_run` the package declares is the only `test_run`: plugin-go declares
// none of that name and keeps the others (D27). Provider side only: the user
// decided `heph validate` gets no warning of its own for this.
#[tokio::test]
async fn go_user_declared_companion_wins() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("companions")?;
    let build = dir.path().join("pay").join("BUILD");
    let mut content = std::fs::read_to_string(&build)?;
    content.push_str(
        "\ntarget(name = \"test_run\", driver = \"bash\", run = \"printf mine > $OUT\", out = \"mine.txt\")\n",
    );
    std::fs::write(&build, content)?;
    // go asked first: with the buildfile provider first, it would answer
    // every `test_run` before plugin-go is asked, whatever plugin-go does.
    let ws = make_workspace_go_first(dir, true)?;

    // The buildfile provider answers a name under any args, so go's listed
    // `test_run@v=…` resolves too — to the user's target.
    let mut resolved = Vec::new();
    for addr in listed(&ws, "pay").await? {
        if addr.name == "test_run"
            && let Some(spec) = resolve(&ws, &addr.format()).await?
        {
            resolved.push((addr.format(), spec.provider.clone()));
        }
    }
    assert!(
        resolved.contains(&("//pay:test_run".to_string(), "buildfile".to_string())),
        "{resolved:?}"
    );
    assert!(
        resolved.iter().all(|(_, provider)| provider == "buildfile"),
        "plugin-go declared a test_run beside the user's: {resolved:?}"
    );
    let user = resolve(&ws, "//pay:test_run")
        .await?
        .ok_or_else(|| anyhow::anyhow!("the user's //pay:test_run does not resolve"))?;
    assert_eq!(user.provider, "buildfile");
    assert_eq!(user.driver, "bash");
    // Only the declared name: the other companions stay plugin-go's.
    for name in ["test_debug", "xtest_run", "xtest_debug"] {
        let addr = format!("//pay:{name}@v=host");
        let spec = resolve(&ws, &addr)
            .await?
            .unwrap_or_else(|| panic!("{addr} does not resolve"));
        assert_eq!(spec.provider, "go", "{addr}");
    }
    Ok(())
}

// `heph run //pay/...` reaches the companions, which are entrypoints: the
// selection refuses them by name. `heph query //...` lists them all the same
// (D12).
#[tokio::test]
async fn go_companions_in_selection_refused() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;

    let addrs = listed(&ws, "").await?;
    for name in COMPANIONS {
        assert!(
            addrs
                .iter()
                .any(|a| a.package.as_str() == "pay" && a.name == name),
            "query does not list {name}: {addrs:?}"
        );
    }

    // As `heph run //pay/...` does without `--fail-fast`: keep going, so
    // every companion reports.
    let opts = ResultOptions {
        discovery: Discovery::KeepGoing(Gaps::new("//pay/...")),
        ..Default::default()
    };
    let batch = ws
        .engine
        .clone()
        .result(
            ws.engine.new_state_with_fail_fast(false),
            &Matcher::PackagePrefix(PkgBuf::from("pay")),
            OutputMatcher::All,
            &opts,
        )
        .await?;
    let mut refused = BTreeSet::new();
    for (addr, e) in &batch.errors {
        let msg = format!("{e:#}");
        // Not the companions': go lists `build` (every variant) in a library
        // package and declines it there, and a package selection fails on
        // that today, companions or not.
        if addr.name == "build"
            && downcast_chain_ref::<hplugin::error::TargetFailure>(e).is_some_and(|f| {
                downcast_chain_ref::<hplugin::error::TargetNotFoundError>(&f.source).is_some()
            })
        {
            continue;
        }
        let refusal = downcast_chain_ref::<EntrypointNotBuildable>(e)
            .unwrap_or_else(|| panic!("{addr} failed the selection, not refused: {msg}"));
        assert_eq!(&refusal.addr, addr);
        assert!(
            msg.contains(&addr.format()),
            "the refusal names {addr}: {msg}"
        );
        refused.insert(addr.name.clone());
    }
    assert_eq!(refused, BTreeSet::from(COMPANIONS.map(str::to_string)));
    // The rest of the package still built: the selection refused only them.
    assert!(!batch.ok.is_empty());
    Ok(())
}

// `label(test)` over a Go package runs `:test` and `:xtest`, never a
// companion (D12).
#[tokio::test]
async fn label_test_selection_skips_ide_companions() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let m = Matcher::And(vec![
        Matcher::PackagePrefix(PkgBuf::from("pay")),
        Matcher::Label("test".to_string()),
    ]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let batch = ws
        .engine
        .clone()
        .result(
            rs.clone(),
            &m,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    drop(rs);
    assert!(batch.errors.is_empty(), "{:#?}", batch.errors);

    let mut started = BTreeSet::new();
    while let Ok(ev) = rx.try_recv() {
        if let heph::engine::event::BuildEventKind::ResultStart { addr, .. } = &ev.kind
            && let Ok(addr) = parse_addr(addr)
        {
            started.insert(addr.name.clone());
        }
    }
    for want in ["test", "xtest"] {
        assert!(started.contains(want), "{want} never ran: {started:?}");
    }
    for name in COMPANIONS {
        assert!(!started.contains(name), "{name} ran: {started:?}");
    }
    Ok(())
}

// Companions list under the same host-variant rule as the tests they run: the
// variants of `test_run`/`test_debug` are `test`'s, those of
// `xtest_run`/`xtest_debug` are `xtest`'s — a variant that cannot run here
// (`linux_amd64` off linux/amd64) has a `build_test` and no companion.
#[tokio::test]
async fn go_companions_follow_host_variant_rule() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let addrs = listed(&ws, "pay").await?;
    let variants = |name: &str| -> BTreeSet<String> {
        addrs
            .iter()
            .filter(|a| a.name == name)
            .map(|a| {
                a.format()
                    .split_once('@')
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_default()
            })
            .collect()
    };

    let test = variants("test");
    let build_test = variants("build_test");
    assert!(!test.is_empty(), "{addrs:?}");
    assert!(test.is_subset(&build_test), "{test:?} vs {build_test:?}");
    if (hcore::htplatform::os(), hcore::htplatform::arch()) != ("linux", "amd64") {
        // Not vacuous: the fixture's variants include one this host cannot run.
        assert!(test.len() < build_test.len(), "{test:?} vs {build_test:?}");
    }
    for name in ["test_run", "test_debug"] {
        assert_eq!(variants(name), test, "{name}");
    }
    let xtest = variants("xtest");
    assert!(!xtest.is_empty(), "{addrs:?}");
    for name in ["xtest_run", "xtest_debug"] {
        assert_eq!(variants(name), xtest, "{name}");
    }
    Ok(())
}

// The per-function button's args, with `{symbol}` = `TestA`, run `TestA` and
// not `TestAB`: the pattern is anchored. Without them both run.
#[tokio::test]
async fn go_test_run_runs_one_test() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let addr = "//pay:test_run@v=host";
    let args = symbol_row(&ws, addr, "TestA", None).await?;
    assert_eq!(args, ["-test.run", "^TestA$"]);

    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("one");
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(invoke(&ws, addr, &argv, &out, &[]).await?, Exit::Code(0));
    assert_eq!(recorded(&out), ["TestA"]);

    // Not vacuous: unfiltered, `TestAB` runs too.
    let out = tmp.path().join("all");
    assert_eq!(invoke(&ws, addr, &[], &out, &[]).await?, Exit::Code(0));
    let all = recorded(&out);
    assert!(all.contains(&"TestAB".to_string()), "{all:?}");
    Ok(())
}

// The debug per-test row, rendered as an editor renders it, is delve's
// `--listen` and then, after `--`, the test binary's filter, which runs
// `TestA` alone. No debugger needed: what follows `--` reaches the binary
// verbatim, so running it through `:test_run` runs what delve would.
// `go_test_debug_builds_dlv_lazily` runs the row under delve itself.
#[tokio::test]
async fn go_test_debug_symbol_row_runs_one_test() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let row = symbol_row(&ws, "//pay:test_debug@v=host", "TestA", Some(4711)).await?;
    assert_eq!(
        row,
        ["--listen=127.0.0.1:4711", "--", "-test.run", "^TestA$"]
    );
    let test_args = match row.iter().position(|a| a == "--") {
        Some(i) => &row[i + 1..],
        None => anyhow::bail!("no `--` in {row:?}"),
    };

    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("one");
    let argv: Vec<&str> = test_args.iter().map(String::as_str).collect();
    assert_eq!(
        invoke(&ws, "//pay:test_run@v=host", &argv, &out, &[]).await?,
        Exit::Code(0)
    );
    assert_eq!(recorded(&out), ["TestA"]);
    Ok(())
}

// I3, D13: resolving a file builds nothing but its package's `_golist`
// (plugin-go's `get` needs `TestGoFiles`), at most once per package however
// many of its files are opened, however often, and however deep below it the
// file sits (`testdata` is not a package of its own).
//
// A non-test file in a package with no tests still runs its package's
// `_golist`, once: `list` cannot report a trusted "no `heph.source`" for that
// package's `test`, since a `go_src` codegen target (a label query only `get`
// resolves) may write a `_test.go` that is not on disk yet.
#[tokio::test]
async fn go_file_open_runs_golist_at_most_once_per_package() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("companions")?;
    let deep = dir.path().join("pay/testdata/a/b");
    std::fs::create_dir_all(&deep)?;
    std::fs::write(deep.join("x.go"), "package b\n")?;
    std::fs::create_dir_all(dir.path().join("lib"))?;
    std::fs::write(
        dir.path().join("lib/lib.go"),
        "package lib\n\nfunc F() int { return 1 }\n",
    )?;
    let ws = make_workspace(dir)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // Each open is its own request, as an editor's are.
    let open = |path: &'static str| {
        let ws = &ws;
        let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
        async move {
            Arc::clone(&ws.engine)
                .file_actions(rs, ws.dir.path(), Path::new(path), None)
                .await
        }
    };
    // Each `_golist` the opens since the last call started, and how many of
    // them ran (a cache miss) rather than being served.
    let mut drain = || {
        let (started, outcomes) = drain_events(&mut rx);
        let golist = |addr: &String| addr.contains(":_golist");
        let lists: BTreeSet<String> = started.into_iter().filter(golist).collect();
        let runs = outcomes
            .iter()
            .filter(|(a, o)| golist(a) && *o == hcore::events::CacheOutcomeKind::Miss)
            .count();
        (lists, runs)
    };

    for _ in 0..2 {
        let lib = open("lib/lib.go").await?;
        assert!(lib.rows.is_empty(), "{:?}", lib.rows);
    }
    let (lists, runs) = drain();
    assert!(lists.iter().all(|a| a.starts_with("//lib:")), "{lists:?}");
    assert!(runs <= 1, "go list ran {runs} times for lib");

    let mut rows = BTreeSet::new();
    for _ in 0..2 {
        for path in ["pay/testdata/a/b/x.go", "pay/pay.go", "pay/pay_test.go"] {
            rows.extend(open(path).await?.rows.into_iter().map(|r| r.addr));
        }
    }
    assert!(
        rows.iter().any(|a| a.starts_with("//pay:test")),
        "not vacuous: pay's files have rows: {rows:?}"
    );
    let (lists, runs) = drain();
    assert!(
        !lists.is_empty() && lists.iter().all(|a| a.starts_with("//pay:")),
        "only the owner's go list ran: {lists:?}"
    );
    assert_eq!(runs, 1, "go list ran once for pay: {lists:?}");
    Ok(())
}

// ---- testify suites ----

/// A symbol button the resolver makes on a file: its row's target name, its
/// label, the symbol, and the argv after the command's `--` (the companion's
/// args).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Button {
    target: String,
    label: String,
    symbol: String,
    args: Vec<String>,
}

/// Every symbol button the resolver makes on `path`, as an editor opening it
/// gets them.
async fn buttons(ws: &htestkit::Workspace, path: &str) -> anyhow::Result<Vec<Button>> {
    let actions = Arc::clone(&ws.engine)
        .file_actions(ws.engine.new_state(), ws.dir.path(), Path::new(path), None)
        .await?;
    let mut out = Vec::new();
    for row in actions.rows {
        let target = parse_addr(&row.addr)?.name.clone();
        for s in row.symbols {
            let args = s
                .command
                .iter()
                .position(|a| a == "--")
                .and_then(|i| s.command.get(i + 1..))
                .unwrap_or_default()
                .to_vec();
            out.push(Button {
                target: target.clone(),
                label: s.label,
                symbol: s.name,
                args,
            });
        }
    }
    out.sort();
    Ok(out)
}

/// The (target, label, symbol) of the buttons labelled with a suite.
fn suite_buttons(buttons: &[Button]) -> Vec<(&str, &str, &str)> {
    buttons
        .iter()
        .filter(|b| b.label.ends_with(')'))
        .map(|b| (b.target.as_str(), b.label.as_str(), b.symbol.as_str()))
        .collect()
}

// O17: a testify suite with one runner gets a button per method on the
// companions of its own test binary, labelled with the suite, whichever file
// of the binary the runner is in. A suite built by a helper (`OrphanSuite`),
// run by two test functions (`TwiceSuite`) or by a runner that runs another
// suite too (`PairASuite`, `PairBSuite`) gets none; the external binary's
// suite (`ExtSuite`) is on `xtest_*` only.
#[tokio::test]
async fn go_testify_suite_methods_get_buttons() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;

    let internal = buttons(&ws, "suites/math_test.go").await?;
    assert_eq!(
        suite_buttons(&internal),
        [
            ("test_debug", "debug (MathSuite)", "TestAdd"),
            ("test_debug", "debug (MathSuite)", "TestAddZero"),
            ("test_run", "run (MathSuite)", "TestAdd"),
            ("test_run", "run (MathSuite)", "TestAddZero"),
        ],
        "{internal:#?}"
    );
    // The runners keep their own per-test buttons.
    for runner in ["TestOrphan", "TestTwiceA", "TestPair", "TestPlain"] {
        assert!(
            internal
                .iter()
                .any(|b| b.target == "test_run" && b.label == "run test" && b.symbol == runner),
            "{runner}: {internal:#?}"
        );
    }

    let external = buttons(&ws, "suites/suites_ext_test.go").await?;
    assert_eq!(
        suite_buttons(&external),
        [
            ("xtest_debug", "debug (ExtSuite)", "TestExtAdd"),
            ("xtest_run", "run (ExtSuite)", "TestExtAdd"),
        ],
        "{external:#?}"
    );

    // A package without testify keeps its single entry.
    let plain = buttons(&ws, "pay/pay_test.go").await?;
    assert!(suite_buttons(&plain).is_empty(), "{plain:#?}");
    Ok(())
}

// A suite method's button, run through `:test_run`, runs that method alone:
// `-testify.m` is anchored, so `TestAddZero` stays out, and `-test.run` names
// the runner, so no other test runs. The debug row's args after delve's `--`
// are the same filter.
#[tokio::test]
async fn go_testify_symbol_row_runs_one_method() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let all = buttons(&ws, "suites/math_test.go").await?;
    let button = |target: &str| {
        all.iter()
            .find(|b| b.target == target && b.symbol == "TestAdd" && b.label.ends_with(')'))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no {target} button for TestAdd: {all:#?}"))
    };
    let run = button("test_run")?;
    assert_eq!(
        run.args,
        ["-test.run", "^TestMath$", "-testify.m", "^TestAdd$"]
    );
    let debug = button("test_debug")?;
    let after_delve = match debug.args.iter().position(|a| a == "--") {
        Some(i) => &debug.args[i + 1..],
        None => anyhow::bail!("no `--` in {:?}", debug.args),
    };
    assert_eq!(after_delve, run.args.as_slice());

    let addr = "//suites:test_run@v=host";
    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("one");
    let argv: Vec<&str> = run.args.iter().map(String::as_str).collect();
    assert_eq!(invoke(&ws, addr, &argv, &out, &[]).await?, Exit::Code(0));
    assert_eq!(recorded(&out), ["MathSuite.TestAdd"]);

    // Not vacuous: unfiltered, the other method and the other tests run too.
    let out = tmp.path().join("all");
    assert_eq!(invoke(&ws, addr, &[], &out, &[]).await?, Exit::Code(0));
    let ran = recorded(&out);
    for line in ["MathSuite.TestAddZero", "TestPlain"] {
        assert!(ran.iter().any(|l| l == line), "{line}: {ran:?}");
    }
    Ok(())
}

// ---- test_debug and delve ----

/// The package of plugin-go's pinned delve: `@heph/go/dlv/<version>`.
const DLV_PKG_PREFIX: &str = "@heph/go/dlv/";

/// Whether `addr`, as an event names it, is plugin-go's delve.
fn is_dlv(addr: &str) -> bool {
    parse_addr(addr)
        .is_ok_and(|a| a.name == "dlv" && a.package.as_str().starts_with(DLV_PKG_PREFIX))
}

/// The addrs whose result the events in `rx` started, and the cache outcomes
/// they reported.
fn drain_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<heph::engine::event::BuildEvent>,
) -> (Vec<String>, Vec<(String, hcore::events::CacheOutcomeKind)>) {
    use heph::engine::event::BuildEventKind;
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

/// A free loopback port for delve to listen on.
fn free_port() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// One call to delve's JSON-RPC API (`--api-version=2`, Go's `net/rpc/jsonrpc`):
/// the request on one line, the reply on the next.
async fn dlv_call(
    conn: &mut tokio::io::BufStream<tokio::net::TcpStream>,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let req = serde_json::json!({"method": method, "params": [params], "id": id});
    conn.write_all(format!("{req}\n").as_bytes()).await?;
    conn.flush().await?;
    let mut line = String::new();
    conn.read_line(&mut line).await?;
    let mut reply: serde_json::Value = serde_json::from_str(&line)
        .map_err(|e| anyhow::anyhow!("{method}: reply {line:?} is not JSON: {e}"))?;
    if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("{method}: {err}");
    }
    reply
        .get_mut("result")
        .map(serde_json::Value::take)
        .ok_or_else(|| anyhow::anyhow!("{method}: no result in {line:?}"))
}

/// Attach to the headless delve on `port` as an editor would, once it
/// listens: list the debugged binary's source files matching `filter`,
/// continue the test process (no breakpoint is set) until it exits, then
/// detach, which ends delve.
async fn dlv_session(port: u16, filter: &str) -> anyhow::Result<Vec<String>> {
    // Delve is built first: give the build its time, then the connect.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1800);
    let stream = loop {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Ok(stream) => break stream,
            Err(e) if tokio::time::Instant::now() > deadline => {
                anyhow::bail!("delve never listened on {port}: {e}")
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
        }
    };
    let mut conn = tokio::io::BufStream::new(stream);
    let listed = dlv_call(
        &mut conn,
        1,
        "RPCServer.ListSources",
        serde_json::json!({"Filter": filter}),
    )
    .await?;
    let sources = match listed.get("Sources").and_then(serde_json::Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect(),
        None => anyhow::bail!("ListSources: no Sources in {listed}"),
    };
    // Headless delve holds the process at its entry: run it to its exit, so
    // the tests the row selected run and record.
    let state = dlv_call(
        &mut conn,
        2,
        "RPCServer.Command",
        serde_json::json!({"name": "continue"}),
    )
    .await?;
    anyhow::ensure!(
        state.pointer("/State/exited") == Some(&serde_json::Value::Bool(true)),
        "continue did not run the test process to its exit: {state}"
    );
    // The server stops on detach and may close the connection before it
    // replies; what matters is that delve exits, which the invoke reports.
    let _detached = dlv_call(
        &mut conn,
        3,
        "RPCServer.Detach",
        serde_json::json!({"Kill": true}),
    )
    .await;
    Ok(sources)
}

/// Whether `DevToolsSecurity -status` reports developer mode disabled. A
/// failure to ask counts as authorized: the test then runs as before.
#[cfg(target_os = "macos")]
fn debugging_unauthorized() -> bool {
    std::process::Command::new("DevToolsSecurity")
        .arg("-status")
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout).contains("disabled")
                || String::from_utf8_lossy(&out.stderr).contains("disabled")
        })
}

// Delve is built when `:test_debug` runs, and not before: listing the
// package, resolving the companion's spec, running `:test` and invoking
// `:test_run` never ask for it. Then `:test_debug`, invoked with the rendered
// per-test debug row for `TestA`, builds it from the pinned module and runs
// the test binary under it: an editor attaching sees the sources the binary
// names, and continuing runs `TestA` alone.
#[tokio::test]
async fn go_test_debug_builds_dlv_lazily() -> anyhow::Result<()> {
    require_go!();
    // Test-only, and the user's decision (2026-12-01): on macOS delve attaches
    // through Xcode's `debugserver`, which waits for an authorization prompt
    // when developer mode is off, so the run hangs rather than failing. Skip
    // there instead; linux CI runs it.
    #[cfg(target_os = "macos")]
    if debugging_unauthorized() {
        eprintln!(
            "skipping: debugging is not authorized on this Mac (`DevToolsSecurity -status` \
             says disabled), so delve's debugserver would wait for a prompt; run \
             `sudo DevToolsSecurity -enable` to run this test"
        );
        return Ok(());
    }
    let ws = make_workspace(fixture("companions")?)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let listed = listed(&ws, "pay").await?;
    assert!(
        listed.iter().any(|a| a.name == "test_debug"),
        "not vacuous: the package has a test_debug: {listed:?}"
    );
    assert!(!listed.iter().any(|a| is_dlv(&a.format())), "{listed:?}");
    let debug = resolve(&ws, "//pay:test_debug@v=host")
        .await?
        .ok_or_else(|| anyhow::anyhow!("//pay:test_debug does not resolve"))?;
    let run = strings(debug.config.get("run")).join(" ");
    assert!(run.contains(&format!("//{DLV_PKG_PREFIX}")), "{run}");

    let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
    let batch = ws
        .engine
        .clone()
        .result(
            rs.clone(),
            &Matcher::Addr(parse_addr("//pay:test@v=host")?),
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    drop(rs);
    assert!(batch.errors.is_empty(), "{:#?}", batch.errors);
    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("run");
    let rs = ws.engine.new_state_with_events(true, Some(tx.clone()));
    assert_eq!(
        invoke_in(&ws, rs, "//pay:test_run@v=host", &[], &out, &[]).await?,
        Exit::Code(0)
    );
    let (started, _) = drain_events(&mut rx);
    assert!(
        started.iter().any(|a| a.contains(":build_test")),
        "not vacuous: the test binary was built: {started:?}"
    );
    assert!(!started.iter().any(|a| is_dlv(a)), "{started:?}");

    // The per-test debug button, rendered as an editor renders it.
    let port = free_port()?;
    let row = symbol_row(&ws, "//pay:test_debug@v=host", "TestA", Some(port)).await?;
    let args: Vec<&str> = row.iter().map(String::as_str).collect();
    let out = tmp.path().join("debug");
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let session = invoke_in(&ws, rs, "//pay:test_debug@v=host", &args, &out, &[]);
    tokio::pin!(session);
    let sources = tokio::select! {
        exit = &mut session => anyhow::bail!("test_debug ended before delve listened: {exit:?}"),
        sources = dlv_session(port, "pay") => sources?,
    };
    assert_eq!(session.await?, Exit::Code(0));
    assert!(
        sources.iter().any(|s| s == "pay/pay.go"),
        "delve sees the package-relative source: {sources:?}"
    );
    // The row's filter reached the test binary through delve: `TestA` ran,
    // `TestAB` did not.
    assert_eq!(recorded(&out), ["TestA"]);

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

// E3: the test binary `:test_debug` runs names its sources by their path in
// the workspace, never by the sandbox it was compiled in (the compile's
// `-trimpath=<sandbox root>`), so delve maps a breakpoint with no `path_map`.
#[tokio::test]
async fn go_test_debug_binary_has_no_sandbox_paths() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("companions")?)?;
    let result = ws.run("//pay:build_test@v=host").await?;
    let binary = artifact_bytes(&result);
    assert!(!binary.is_empty(), "build_test produced a binary");

    let contains = |needle: &[u8]| binary.windows(needle.len()).any(|w| w == needle);
    // Every sandbox lives under the workspace's home, `<workspace>/.heph`; the
    // workspace may be reached through a symlink (`/var` → `/private/var`).
    let root = ws.dir.path();
    let mut roots = vec![root.to_path_buf()];
    if let Ok(canonical) = root.canonicalize()
        && canonical != root
    {
        roots.push(canonical);
    }
    for root in &roots {
        let root = root.to_string_lossy();
        assert!(
            !contains(root.as_bytes()),
            "the test binary names a path under {root}"
        );
    }
    assert!(
        !contains(b".heph/sandbox"),
        "the test binary names a sandbox"
    );
    // Not vacuous: the sources are named, by their workspace-relative paths.
    for source in ["pay/pay.go", "pay/pay_test.go"] {
        assert!(contains(source.as_bytes()), "{source} is not in the binary");
    }
    Ok(())
}
