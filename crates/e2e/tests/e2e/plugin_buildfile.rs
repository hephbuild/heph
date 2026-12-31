#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use heph::engine::ResultOptions;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use heph::htvalue::Value as TargetSpecValue;
// ── Discovery ────────────────────────────────────────────────────────────────

// A BUILD evaluation error in the matcher phase comes out of `engine.result` as
// a raw `Err`. It is NOT recorded in the failure registry of the request. The
// run command must propagate it: a command that reads the registry alone loses
// the error and exits 0.
#[tokio::test]
async fn test_result_matcher_eval_error_not_in_registry() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("broken", "this is not valid starlark @#$");

    let e = ws.engine.clone();
    let rs = e.new_state();
    let matcher = Matcher::Package(PkgBuf::from("broken"));
    let res = e
        .result(
            rs.clone(),
            &matcher,
            heph::engine::OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;

    // The evaluation error is a returned `Err`.
    let err = res.err().expect("expected matcher eval error");
    assert!(
        format!("{err:#}").contains("broken"),
        "error should mention the broken package: {err:#}"
    );
    // It is NOT in the failure registry, so a command that only drains the
    // registry (and drops the returned `Err`) loses it.
    assert!(
        rs.take_failures().is_empty(),
        "matcher-phase eval error must not be recorded as a TargetFailure"
    );
    Ok(())
}

// A package's failed evaluation is kept only for the request that saw it, and
// the next request evaluates again. Without this, a long-lived engine (the
// BUILD-file LSP, a watch loop) still fails with the old error after the BUILD
// file is fixed: https://github.com/hephbuild/heph/issues/703
#[tokio::test]
async fn test_fixed_build_file_is_seen_by_the_next_request() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("a", "this is not valid starlark @#$");

    let err = ws
        .get_spec("//a:t")
        .await
        .err()
        .expect("a broken BUILD file fails the request");
    // The engine's probe frame names it: ``probing package `//a` ``.
    assert!(
        format!("{err:#}").contains("`//a`"),
        "names the package: {err:#}"
    );

    ws.write_build_file("a", r#"target(name = "t", driver = "bash", run = "true")"#);

    let spec = ws.get_spec("//a:t").await?;
    assert_eq!(spec.addr.format(), "//a:t");
    Ok(())
}

// The same, for a package that fails *after* its file is parsed. A target
// declared twice is refused when the package's files are merged, and by then
// the file's parse is cached. A retry that merges the cached parse again keeps
// the old error after the fix.
#[tokio::test]
async fn test_fixed_duplicate_target_is_seen_by_the_next_request() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "a",
        r#"
target(name = "t", driver = "bash", run = "true")
target(name = "t", driver = "exec", run = "true")
"#,
    );

    let err = ws
        .get_spec("//a:t")
        .await
        .err()
        .expect("a target declared twice fails the request");
    assert!(
        format!("{err:#}").contains("declared twice"),
        "names the duplicate: {err:#}"
    );

    ws.write_build_file("a", r#"target(name = "t", driver = "bash", run = "true")"#);

    let spec = ws.get_spec("//a:t").await?;
    assert_eq!(spec.addr.format(), "//a:t");
    Ok(())
}

// The same, when the bug is in a `load()`ed helper. The helper itself evaluates,
// and only its macro fails, when the package calls it. A retry that reads the
// cached helper keeps the old `fail` after the helper is fixed.
#[tokio::test]
async fn test_fixed_load_helper_is_seen_by_the_next_request() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("defs.BUILD", "def mk():\n    fail(\"broken macro\")\n");
    ws.write_build_file("a", "load(\"//defs.BUILD\", \"mk\")\nmk()\n");

    let err = ws
        .get_spec("//a:t")
        .await
        .err()
        .expect("a failing macro fails the request");
    assert!(
        format!("{err:#}").contains("broken macro"),
        "names the failure: {err:#}"
    );

    ws.write_file(
        "defs.BUILD",
        "def mk():\n    target(name = \"t\", driver = \"bash\", run = \"true\")\n",
    );

    let spec = ws.get_spec("//a:t").await?;
    assert_eq!(spec.addr.format(), "//a:t");
    Ok(())
}

#[tokio::test]
async fn test_nested_package_discovered() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "a/b/c",
        r#"target(name = "deep", driver = "bash", run = "true")"#,
    );

    let spec = ws.get_spec("//a/b/c:deep").await?;
    assert_eq!(spec.addr.package.as_str(), "a/b/c");
    Ok(())
}

#[tokio::test]
async fn test_missing_build_file_not_found() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("nopkg/some_file.txt", "hello");

    assert!(ws.get_spec("//nopkg:anything").await.is_err());
    Ok(())
}

// ── glob() ───────────────────────────────────────────────────────────────────

// A package-relative `exclude` must exclude. The fs driver matches the pattern
// and the excludes against paths relative to the workspace root. So `vendor/**`
// in `//pkg` needs the package prefix: without it, it is tested against
// `pkg/vendor/x.txt`, matches nothing, and the files it names become sources.
#[tokio::test]
async fn test_glob_exclude_is_package_relative() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("pkg/keep.txt", "keep");
    ws.write_file("pkg/sub/nested.txt", "nested");
    ws.write_file("pkg/vendor/skip.txt", "skip");
    ws.write_file("pkg/vendor/deep/skip.txt", "skip");
    ws.write_build_file(
        "pkg",
        r#"
target(
    name = "t",
    driver = "bash",
    deps = {"src": [glob("**/*.txt", exclude = ["vendor/**"])]},
    out = "out.txt",
    run = 'for f in $SRC_SRC; do echo "$f"; done | sort > $OUT',
)
"#,
    );

    let result = ws.run("//pkg:t").await?;
    let listed = common::artifact_string(&result);

    assert!(listed.contains("keep.txt"), "sourced files: {listed:?}");
    assert!(listed.contains("nested.txt"), "sourced files: {listed:?}");
    assert!(
        !listed.contains("vendor"),
        "package-relative exclude must drop pkg/vendor/**, got: {listed:?}"
    );
    Ok(())
}

// With `abs = True`, neither the pattern nor the excludes get the package
// prefix, so an exclude can be relative to the workspace root.
#[tokio::test]
async fn test_glob_exclude_abs_is_root_relative() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("pkg/keep.txt", "keep");
    ws.write_file("vendor/skip.txt", "skip");
    ws.write_build_file(
        "pkg",
        r#"
target(
    name = "t",
    driver = "bash",
    deps = {"src": [glob("**/*.txt", exclude = ["vendor/**"], abs = True)]},
    out = "out.txt",
    run = 'for f in $SRC_SRC; do echo "$f"; done | sort > $OUT',
)
"#,
    );

    let result = ws.run("//pkg:t").await?;
    let listed = common::artifact_string(&result);

    assert!(listed.contains("keep.txt"), "sourced files: {listed:?}");
    assert!(
        !listed.contains("vendor"),
        "abs exclude must drop the root-level vendor/**, got: {listed:?}"
    );
    Ok(())
}

// ── Spec assertions ──────────────────────────────────────────────────────────

#[tokio::test]
async fn test_spec_driver_field() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", run = "true")"#,
    );

    let spec = ws.get_spec("//pkg:t").await?;
    assert_eq!(spec.driver, "bash");
    Ok(())
}

#[tokio::test]
async fn test_spec_run_string() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", run = "echo hello")"#,
    );

    let spec = ws.get_spec("//pkg:t").await?;
    match spec.config.get("run") {
        Some(TargetSpecValue::String(s)) => assert_eq!(s, "echo hello"),
        other => panic!("expected String, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn test_spec_run_list() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", run = ["step1", "step2"])"#,
    );

    let spec = ws.get_spec("//pkg:t").await?;
    match spec.config.get("run") {
        Some(TargetSpecValue::List(items)) => {
            assert_eq!(items.len(), 2);
            assert!(matches!(&items[0], TargetSpecValue::String(s) if s == "step1"));
            assert!(matches!(&items[1], TargetSpecValue::String(s) if s == "step2"));
        }
        other => panic!("expected List, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn test_spec_out_field() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", run = "true", out = "result.txt")"#,
    );

    let spec = ws.get_spec("//pkg:t").await?;
    match spec.config.get("out") {
        Some(TargetSpecValue::String(s)) => assert_eq!(s, "result.txt"),
        other => panic!("expected String, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn test_spec_labels() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", run = "true", labels = ["team-foo", "ci_lint2"])"#,
    );

    let spec = ws.get_spec("//pkg:t").await?;
    assert!(
        spec.labels.contains(&"team-foo".to_string()),
        "labels: {:?}",
        spec.labels
    );
    assert!(
        spec.labels.contains(&"ci_lint2".to_string()),
        "labels: {:?}",
        spec.labels
    );
    Ok(())
}

/// A label outside `[A-Za-z0-9_-]+` is rejected where it is declared, because no
/// `label(...)` query could name it.
#[tokio::test]
async fn test_spec_label_outside_the_grammar_is_rejected() -> anyhow::Result<()> {
    for bad in [r#"["//team:foo"]"#, r#"["needs review"]"#, r#"[""]"#] {
        let ws = Workspace::new();
        ws.write_build_file(
            "pkg",
            &format!(r#"target(name = "t", driver = "bash", run = "true", labels = {bad})"#),
        );

        let err = ws
            .get_spec("//pkg:t")
            .await
            .err()
            .unwrap_or_else(|| panic!("labels = {bad} should not evaluate"));
        let chain = format!("{err:#}");
        assert!(chain.contains("label"), "labels = {bad}: {chain}");
    }
    Ok(())
}

#[tokio::test]
async fn test_spec_addr_matches_request() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "mypkg",
        r#"target(name = "mytgt", driver = "bash", run = "true")"#,
    );

    let spec = ws.get_spec("//mypkg:mytgt").await?;
    assert_eq!(spec.addr.package.as_str(), "mypkg");
    assert_eq!(spec.addr.name, "mytgt");
    Ok(())
}

#[tokio::test]
async fn test_spec_multiple_targets_in_one_file() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "multi",
        r#"
target(name = "a", driver = "bash", run = "true")
target(name = "b", driver = "exec", run = "true")
"#,
    );

    let sa = ws.get_spec("//multi:a").await?;
    let sb = ws.get_spec("//multi:b").await?;

    assert_eq!(sa.driver, "bash");
    assert_eq!(sb.driver, "exec");
    Ok(())
}

#[tokio::test]
async fn test_spec_unknown_target_in_existing_package() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        r#"target(name = "real", driver = "bash", run = "true")"#,
    );

    assert!(ws.get_spec("//pkg:ghost").await.is_err());
    Ok(())
}
