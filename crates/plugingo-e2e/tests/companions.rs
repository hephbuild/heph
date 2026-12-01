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
    fixture, make_workspace, make_workspace_go_first, make_workspace_host_under_runner, require_go,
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
    match Arc::clone(&ws.engine)
        .invoke(ws.engine.new_state(), req)
        .await?
    {
        InvokeOutcome::Exited(exit) => Ok(exit),
        InvokeOutcome::Failed(e) => Err(e.context(format!("invoking {addr}"))),
        other => anyhow::bail!("invoking {addr}: unexpected outcome {other:?}"),
    }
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
    let spec = resolve(&ws, addr)
        .await?
        .ok_or_else(|| anyhow::anyhow!("{addr} does not resolve"))?;
    let symbols = match source(&spec).and_then(|s| s.get("symbols")) {
        Some(Value::Map(m)) => m,
        other => panic!("{addr}: symbols is {other:?}"),
    };
    let args: Vec<String> = strings(symbols.get("args"))
        .iter()
        .map(|a| a.replace("{symbol}", "TestA"))
        .collect();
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
