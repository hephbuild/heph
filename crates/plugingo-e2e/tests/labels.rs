#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use common::{artifact_paths, fixture, make_workspace, require_go};
use futures::TryStreamExt;
use heph::engine::listed::ListedFactMismatch;
use heph::htaddr::Addr;
use heph::htmatcher::{CodegenKind, Matcher};
use heph::htpkg::PkgBuf;
use std::collections::BTreeSet;

/// The race fixture, with a `pre_run` test state under `//racy` only: its test
/// runners switch to `bash`, `//clean`'s stay `exec`.
fn race_with_pre_run() -> anyhow::Result<hcore::fsutil::TempDir> {
    let dir = fixture("race")?;
    std::fs::write(
        dir.path().join("racy").join("BUILD"),
        r#"provider_state(provider = "go", test = {"pre_run": ["true"]})"#,
    )?;
    Ok(dir)
}

/// The `with_dep` fixture, whose `//lib` has a test and declares `test.gen`.
fn with_test_gen() -> anyhow::Result<hcore::fsutil::TempDir> {
    let dir = fixture("with_dep")?;
    let lib = dir.path().join("lib");
    std::fs::write(
        lib.join("BUILD"),
        r#"provider_state(provider = "go", test = {"gen": {"out": ["testdata/*.golden"]}})"#,
    )?;
    std::fs::write(lib.join("lib_test.go"), "package lib\n")?;
    Ok(dir)
}

// The go provider's `list` reports the labels, the driver and `has_codegen` of
// each target. When these facts rule a target out, a walk trusts them and does
// not resolve the spec. So every known listed fact must be exactly what `get`
// and `parse` return.
//
// `heph validate` makes this check, and the test runs it over four fixtures.
// Together they have lint/format (a golangci config), a binary, internal tests,
// external (`_test` package) tests, a package with `test.gen`, and a state that
// varies by package (`pre_run` under `//racy`). So the check compares every name
// in the go provider's table, in every variant.
#[tokio::test]
async fn go_listed_facts_equal_spec_and_def() -> anyhow::Result<()> {
    require_go!();
    let all = Matcher::PackagePrefix(PkgBuf::from(""));
    let mut names = BTreeSet::new();
    for (name, dir) in [
        ("with_dep", fixture("with_dep")?),
        ("race", race_with_pre_run()?),
        ("xtest", fixture("xtest")?),
        ("gen", with_test_gen()?),
    ] {
        let ws = make_workspace(dir)?;
        let mismatches = ws
            .engine
            .clone()
            .listed_fact_mismatches(
                ws.engine.new_state(),
                &all,
                heph::engine::Discovery::Complete,
            )
            .await?;
        assert!(mismatches.is_empty(), "{name}: {mismatches:#?}");

        // Not vacuous: collect the names that really resolve, which are the
        // ones the check compared.
        let addrs: Vec<Addr> = ws
            .engine
            .clone()
            .query(
                ws.engine.new_state(),
                &all,
                heph::engine::Discovery::Complete,
            )
            .try_collect()
            .await?;
        let rs = ws.engine.new_state();
        for addr in addrs {
            let spec = ws.engine.clone().get_spec(rs.clone(), &addr).await;
            if heph::engine::query::skip_unresolvable(&addr, spec)?.is_some() {
                names.insert(addr.name.clone());
            }
        }
    }

    // Not vacuous: every family the go provider lists was resolved and checked.
    for want in [
        "_golist",
        "build_lib",
        "build",
        "lint",
        "lint-check",
        "format",
        "format-check",
        "build_test",
        "test",
        "test_race",
        "build_xtest",
        "xtest",
        "xtest_race",
        "test_gen",
        "test_run",
        "test_file",
        "test_debug",
        "xtest_run",
        "xtest_file",
        "xtest_debug",
        "bench_run",
        "xbench_run",
    ] {
        assert!(names.contains(want), "{want} never resolved: {names:?}");
    }
    Ok(())
}

/// The addrs `m` selects, and every `_golist` that was built on the way. A go
/// `get` resolves through its package's `_golist`, so these show which packages
/// had a `get`.
async fn select_counting_golist(
    ws: &htestkit::Workspace,
    m: &Matcher,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let specs: Vec<_> = ws
        .engine
        .clone()
        .query_spec(rs.clone(), m, heph::engine::Discovery::Complete)
        .try_collect()
        .await?;
    drop(rs);
    let mut golists = BTreeSet::new();
    while let Ok(ev) = rx.try_recv() {
        if let heph::engine::event::BuildEventKind::ResultStart { addr, .. } = &ev.kind
            && addr.contains(":_golist")
        {
            golists.insert(addr.clone());
        }
    }
    let mut addrs: Vec<String> = specs.iter().map(|s| s.addr.format()).collect();
    addrs.sort();
    Ok((addrs, golists.into_iter().collect()))
}

// `heph auth status` selects `driver("auth.credential")`. Every go entry lists
// its driver, so none is resolved and no `go list` runs. The credential target
// of the BUILD file is still found.
#[tokio::test]
async fn auth_status_never_gets_go() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    std::fs::write(
        dir.path().join("lib").join("BUILD"),
        r#"target(name = "token", driver = "auth.credential")"#,
    )?;
    let ws = make_workspace(dir)?;
    let m = Matcher::And(vec![
        Matcher::PackagePrefix(PkgBuf::from("")),
        Matcher::Driver("auth.credential".to_string()),
    ]);
    let (addrs, golists) = select_counting_golist(&ws, &m).await?;
    assert_eq!(addrs, vec!["//lib:token"]);
    assert!(golists.is_empty(), "go resolved through {golists:?}");
    Ok(())
}

// Every go name except `format`, `lint` and `test_gen` lists
// `has_codegen = false`, so `tree_output()` drops it without its def. For
// `format` and `lint` the fact is unknown, and for `test_gen` it is true, so the
// def decides.
#[tokio::test]
async fn tree_output_to_reads_has_codegen() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(with_test_gen()?)?;
    let addrs: Vec<Addr> = ws
        .engine
        .clone()
        .query(
            ws.engine.new_state(),
            &Matcher::TreeOutputTo(PkgBuf::from("")),
            heph::engine::Discovery::Complete,
        )
        .try_collect()
        .await?;
    let names: BTreeSet<String> = addrs.iter().map(|a| a.name.clone()).collect();
    assert!(
        names
            .iter()
            .all(|n| n == "format" || n == "lint" || n == "test_gen"),
        "only format/lint/test_gen write a tree: {names:?}"
    );
    assert!(names.contains("format"), "{names:?}");
    assert!(names.contains("test_gen"), "{names:?}");
    Ok(())
}

// `format`, `lint` and `test_gen` list `has_copy = false`, and every other go
// name here `has_codegen = false`: `codegen(copy)` finds a BUILD target that
// writes one without a single `go list`. Whether `format` writes in place is
// known only after `go list`, so `codegen(in_place)` runs it and finds the target.
#[tokio::test]
async fn codegen_copy_never_gets_go() -> anyhow::Result<()> {
    require_go!();
    let dir = with_test_gen()?;
    let build = dir.path().join("lib").join("BUILD");
    let state = std::fs::read_to_string(&build)?;
    std::fs::write(
        &build,
        format!(
            "{state}\ntarget(name = \"gen\", driver = \"bash\", run = \"echo g > $OUT\", out = \"gen.txt\", codegen = \"copy\")\n"
        ),
    )?;
    let ws = make_workspace(dir)?;
    let (addrs, golists) =
        select_counting_golist(&ws, &Matcher::Codegen(CodegenKind::Copy)).await?;
    assert_eq!(addrs, vec!["//lib:gen"]);
    assert!(golists.is_empty(), "go resolved through {golists:?}");

    let (addrs, golists) =
        select_counting_golist(&ws, &Matcher::Codegen(CodegenKind::InPlace)).await?;
    for name in ["format", "test_gen"] {
        assert!(addrs.contains(&format!("//lib:{name}")), "{addrs:?}");
    }
    assert!(!addrs.contains(&"//lib:gen".to_owned()), "{addrs:?}");
    assert!(!golists.is_empty(), "{addrs:?}");
    Ok(())
}

// With a `pre_run` state under `//racy`, the go provider lists the test runners
// there as `bash`, and those under `//clean` as `exec`.
// `go_listed_facts_equal_spec_and_def` checks that the specs agree.
#[tokio::test]
async fn go_test_driver_follows_pre_run_state() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(race_with_pre_run()?)?;
    // This uses only matches that resolve. `query` alone also returns the `test`
    // entries that the go provider lists in packages without tests.
    let listed = |d: &str| {
        let ws = &ws;
        let m = Matcher::Driver(d.to_string());
        async move {
            let (addrs, golists) = select_counting_golist(ws, &m).await?;
            let packages = addrs
                .iter()
                .filter_map(|a| heph::htaddr::parse_addr(a).ok())
                .filter(|a| a.name == "test")
                .map(|a| a.package.as_str().to_string())
                .collect::<BTreeSet<_>>();
            anyhow::Ok((packages, golists))
        }
    };
    let (bash, _) = listed("bash").await?;
    assert_eq!(bash, BTreeSet::from(["racy".to_string()]));
    let (exec, _) = listed("exec").await?;
    assert_eq!(exec, BTreeSet::from(["clean".to_string()]));
    Ok(())
}

// The go provider lists `test`, with its facts, even in a package without test
// files. The listed labels match a BUILD file's `query("label(go-test)")`, but
// `get` declines the target, so it must not become a dep.
#[tokio::test]
async fn go_phantom_test_yes_confirmed_by_get() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("with_dep")?)?;
    let q = heph::htaddr::parse_addr(&format!(
        "//{}:q@expr=label(go-test)",
        heph::pluginquery::PACKAGE
    ))?;
    let spec = ws
        .engine
        .clone()
        .get_spec(ws.engine.new_state(), &q)
        .await?;
    let deps = format!("{:?}", spec.config.get("deps"));
    assert!(!deps.contains(":test"), "a phantom test is a dep: {deps}");
    Ok(())
}

// The buildfile provider never lists `has_codegen`, because only the exec
// driver's `parse` knows it. So listed facts never rule a codegen target of a
// BUILD file out of go's source queries, and the target still reaches the build
// when the engine trusts listed facts.
#[tokio::test]
async fn buildfile_codegen_target_reaches_go_src_under_trust() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("codegen")?;
    let ws = make_workspace(dir)?;
    std::fs::remove_file(ws.dir.path().join("gen.go")).unwrap_or_default();
    // The workspace's engine trusts listed facts by default.
    let result = ws.run("//:build@v=host").await?;
    assert!(!artifact_paths(&result).is_empty(), "no binary was built");
    Ok(())
}

// The go provider lists a bare `build` and every `build@<variant>` in every
// package, and declines them in a library. A BUILD file there may define its own
// `build`, which the buildfile provider then resolves.
//
// Even when the go provider is registered first, its empty label set must not
// replace the labels of the BUILD target. The engine merges every listing of the
// name. These differ, so the spec decides, and the selection is the same as in a
// walk that ignores listed facts.
#[tokio::test]
async fn buildfile_target_shadowing_a_go_listing_is_selected_by_its_own_labels()
-> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    std::fs::write(
        dir.path().join("lib").join("BUILD"),
        r#"target(name = "build", driver = "bash", run = "echo hi > $OUT", out = "o.txt", labels = ["ci"])"#,
    )?;
    let ws = common::make_workspace_go_first(dir, true)?;

    let mut selected = Vec::new();
    for trust in [
        heph::engine::listed::ListedFactsTrust::Trust,
        heph::engine::listed::ListedFactsTrust::Ignore,
    ] {
        let addrs: Vec<Addr> = ws
            .engine
            .clone()
            .query(
                ws.engine.new_state_with_listed_facts_trust(trust),
                &Matcher::Label("ci".to_string()),
                heph::engine::Discovery::Complete,
            )
            .try_collect()
            .await?;
        selected.push(addrs.iter().map(Addr::format).collect::<Vec<_>>());
    }
    assert_eq!(selected[0], selected[1], "trust changed the selection");
    assert!(
        selected[0].contains(&"//lib:build".to_string()),
        "{selected:?}"
    );
    assert!(
        selected[0].iter().all(|a| a.starts_with("//lib:build")),
        "{selected:?}"
    );

    let batch = ws
        .engine
        .clone()
        .result(
            ws.engine.new_state(),
            &Matcher::Label("ci".to_string()),
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert!(!batch.ok.is_empty());

    // The check of `heph validate` still reports go's listings. The bare name
    // claims facts about an addr that the buildfile provider resolves. Each
    // variant (`@v=…`) names an arg that the BUILD target refuses, and the
    // selections above skipped those. The check reports nothing else.
    let mismatches = ws
        .engine
        .clone()
        .listed_fact_mismatches(
            ws.engine.new_state(),
            &Matcher::PackagePrefix(PkgBuf::from("")),
            heph::engine::Discovery::Complete,
        )
        .await?;
    let (mut not_resolver, mut refused) = (0, 0);
    for m in &mismatches {
        match m {
            ListedFactMismatch::NotResolver {
                addr,
                provider,
                resolved_by,
            } if addr.format() == "//lib:build"
                && provider == "go"
                && resolved_by == "buildfile" =>
            {
                not_resolver += 1;
            }
            ListedFactMismatch::ArgsRefused {
                addr,
                provider,
                answered_by,
                arg,
            } if addr.package.as_str() == "lib"
                && addr.name == "build"
                && provider == "go"
                && answered_by == "buildfile"
                && arg == "v" =>
            {
                refused += 1;
            }
            other => panic!("{other}: {mismatches:#?}"),
        }
    }
    assert_eq!(not_resolver, 1, "{mismatches:#?}");
    assert!(refused > 0, "go's variants of //lib:build: {mismatches:#?}");
    Ok(())
}

// `heph i labels --exact` resolves the spec of every addr the providers list. It
// must skip a listed addr that no provider can `get`, and still report the labels
// it found. Otherwise one such addr ends the whole walk with `target not found`.
//
// The go provider lists candidates on purpose, because only `go list` can tell
// which targets a Go package really has. A directory with a `go.mod`/`go.sum` and
// no `.go` file has none of them.
#[tokio::test]
async fn test_labels_over_a_module_with_no_go_files() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("mod_no_go_files")?;
    let ws = make_workspace(dir)?;
    let rs = ws.engine.new_state();
    // The same walk over the whole graph as `heph i labels --exact` without a
    // matcher.
    let labels = ws
        .engine
        .clone()
        .labels(
            rs,
            &Matcher::PackagePrefix(PkgBuf::from("")),
            heph::engine::Discovery::Complete,
            heph::engine::LabelSource::Resolved,
        )
        .await?;

    // Not vacuous: the walk really did resolve specs. `go-build` comes from the
    // root package's `build_lib`, `marker` from the BUILD file next to it.
    assert!(
        labels.contains("go-build"),
        "labels must include the go targets' own label: {labels:?}"
    );
    assert!(
        labels.contains("marker"),
        "labels must include the buildfile target's label: {labels:?}"
    );
    Ok(())
}

/// The labels walk over `//...` with `source`, and every `_golist` built on
/// the way (see [`select_counting_golist`]).
async fn labels_counting_golist(
    ws: &htestkit::Workspace,
    source: heph::engine::LabelSource,
) -> anyhow::Result<(BTreeSet<String>, Vec<String>)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(true, Some(tx));
    let labels = ws
        .engine
        .clone()
        .labels(
            rs.clone(),
            &Matcher::PackagePrefix(PkgBuf::from("")),
            heph::engine::Discovery::Complete,
            source,
        )
        .await?;
    drop(rs);
    let mut golists = BTreeSet::new();
    while let Ok(ev) = rx.try_recv() {
        if let heph::engine::event::BuildEventKind::ResultStart { addr, .. } = &ev.kind
            && addr.contains(":_golist")
        {
            golists.insert(addr.clone());
        }
    }
    Ok((labels, golists.into_iter().collect()))
}

// Plain `heph i labels` reads the labels that the providers list, and runs no
// `go list`. Over a module with no `.go` file, it finds every label that
// `--exact` finds. It may also report a label that only a listed target that
// does not exist has.
#[tokio::test]
async fn listed_labels_over_a_module_with_no_go_files_run_no_go_list() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("mod_no_go_files")?)?;
    let (resolved, resolved_golists) =
        labels_counting_golist(&ws, heph::engine::LabelSource::Resolved).await?;
    // Not vacuous: resolving the go targets does run `go list`.
    assert!(!resolved_golists.is_empty(), "{resolved:?}");

    let ws = make_workspace(fixture("mod_no_go_files")?)?;
    let (listed, listed_golists) =
        labels_counting_golist(&ws, heph::engine::LabelSource::Listed).await?;
    assert!(
        listed.is_superset(&resolved),
        "listed {listed:?} must hold every resolved label {resolved:?}"
    );
    assert_eq!(listed_golists, Vec::<String>::new(), "{listed:?}");
    Ok(())
}
