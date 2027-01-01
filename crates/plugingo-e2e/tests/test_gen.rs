//! `test_gen` end to end: what reaches the tree when a package's tests write
//! files, and when the target is a cache hit again. The recipe of
//! `docs/GO_TEST_GEN.md` is run as the page has it.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use anyhow::Context as _;
use common::{cache_outcomes, make_workspace, require_go};
use hcore::events::CacheOutcomeKind;
use htestkit::Workspace;

/// The code block of the docs page whose first line is `first`, without it.
fn docs_block(first: &str) -> anyhow::Result<&'static str> {
    include_str!("../../../docs/GO_TEST_GEN.md")
        .split("```")
        .filter_map(|block| block.split_once('\n'))
        .find_map(|(_lang, code)| code.strip_prefix(first)?.strip_prefix('\n'))
        .with_context(|| format!("docs/GO_TEST_GEN.md has no block that starts with `{first}`"))
}

fn workspace(files: &[(&str, &str)]) -> anyhow::Result<Workspace> {
    let ws = make_workspace(hcore::fsutil::tempdir().context("tempdir")?)?;
    ws.write_file("go.mod", "module example.com/gen\n\ngo 1.21\n");
    for (path, content) in files {
        ws.write_file(path, content);
    }
    Ok(ws)
}

/// The repo of the docs page: package `render`, with `build` as its BUILD file
/// and tests that call the page's `golden` helper for the files `a` and `b`.
fn docs_workspace(build: &str) -> anyhow::Result<Workspace> {
    let test = format!(
        "package render\n\nimport (\n\t\"bytes\"\n\t\"os\"\n\t\"path/filepath\"\n\t\"testing\"\n)\n\n\
         {}\n\
         func TestRender(t *testing.T) {{\n\
         \tgolden(t, dir+\"a\", []byte(dir+\"new a\"))\n\
         \tgolden(t, dir+\"b\", []byte(dir+\"new b\"))\n}}\n",
        docs_block("// render/render_test.go")?
    );
    workspace(&[
        (
            "tools/go/golden.star",
            docs_block("# tools/go/golden.star")?,
        ),
        ("render/BUILD", build),
        ("render/render_test.go", &test),
    ])
}

/// A Go test file with one test, `Test<name>`, that runs `body`. `write` writes
/// a file, or fails the test.
fn go_test(package: &str, name: &str, body: &str) -> String {
    format!(
        "package {package}\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
         func Test{name}(t *testing.T) {{\n\
         \twrite := func(path string) {{\n\
         \t\tif err := os.WriteFile(path, []byte(\"new\"), 0o644); err != nil {{\n\
         \t\t\tt.Fatal(err)\n\t\t}}\n\t}}\n\
         \t{body}\n}}\n"
    )
}

const WRITES_GOLDEN: &str =
    r#"provider_state(provider = "go", test = {"gen": {"out": ["testdata/*.golden"]}})"#;

/// The file's text, or `None` when there is no file.
fn read(ws: &Workspace, path: &str) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(ws.dir.path().join(path)) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {path}")),
    }
}

#[track_caller]
fn assert_file(ws: &Workspace, path: &str, want: Option<&str>) {
    assert_eq!(read(ws, path).expect(path).as_deref(), want, "{path}");
}

/// What `addr` itself found in the cache; a miss is a run.
async fn outcome(ws: &Workspace, addr: &str) -> anyhow::Result<CacheOutcomeKind> {
    let want = heph::htaddr::parse_addr(addr)?.format();
    let outcomes = cache_outcomes(ws, addr).await?;
    let own: Vec<_> = outcomes.iter().filter(|(a, _)| *a == want).collect();
    match own.as_slice() {
        [(_, outcome)] => Ok(*outcome),
        _ => anyhow::bail!("{want} has {} outcomes: {outcomes:#?}", own.len()),
    }
}

#[tokio::test]
async fn test_gen_updates_and_creates_files() -> anyhow::Result<()> {
    require_go!();
    let ws = docs_workspace(docs_block("# render/BUILD")?)?;
    ws.write_file("render/dir_test.go", "package render\n\nconst dir = \"\"\n");
    ws.write_file("render/testdata/a.golden", "old a");
    let test = "//render:test@v=host";

    let err = ws.run(test).await.err().context("a.golden is stale")?;
    assert!(
        format!("{err:#}").contains("output differs from the golden file"),
        "{err:#}"
    );
    ws.run("//render:test_gen").await?;
    assert_file(&ws, "render/testdata/a.golden", Some("new a"));
    assert_file(&ws, "render/testdata/b.golden", Some("new b"));
    ws.run(test).await?;
    Ok(())
}

// The update changes files that `go list` reads, so the tests run once more.
#[tokio::test]
async fn test_gen_settles_after_two_runs() -> anyhow::Result<()> {
    require_go!();
    let ws = docs_workspace(docs_block("# render/BUILD")?)?;
    ws.write_file("render/dir_test.go", "package render\n\nconst dir = \"\"\n");
    ws.write_file("render/testdata/a.golden", "old a");

    let mut outcomes = Vec::new();
    for _ in 0..3 {
        outcomes.push(outcome(&ws, "//render:test_gen").await?);
    }
    use CacheOutcomeKind::{LocalHit, Miss};
    assert_eq!(outcomes, [Miss, Miss, LocalHit]);
    Ok(())
}

#[tokio::test]
async fn per_variant_test_gen_settles() -> anyhow::Result<()> {
    require_go!();
    let ws = docs_workspace(docs_block("# render/BUILD, per variant")?)?;
    for (file, tag, dir) in [
        ("oss_test.go", "!enterprise", "oss/"),
        ("enterprise_test.go", "enterprise", "enterprise/"),
    ] {
        ws.write_file(
            &format!("render/{file}"),
            &format!("//go:build {tag}\n\npackage render\n\nconst dir = \"{dir}\"\n"),
        );
    }
    let variants = ["oss", "enterprise"];

    // The second round runs once more, over what both variants wrote.
    let mut last = Vec::new();
    for _ in 0..3 {
        last.clear();
        for v in variants {
            last.push(outcome(&ws, &format!("//render:test_gen@v={v}")).await?);
        }
    }
    assert_eq!(last, [CacheOutcomeKind::LocalHit; 2]);
    for v in variants {
        for file in ["a", "b"] {
            assert_file(
                &ws,
                &format!("render/testdata/{v}/{file}.golden"),
                Some(&format!("{v}/new {file}")),
            );
        }
        ws.run(&format!("//render:test@v={v}")).await?;
    }
    Ok(())
}

/// Runs the `test_gen` of a package whose internal test writes `a.golden` over
/// an old one and then does `then`, and whose external test writes `b.golden`.
/// Returns its error.
async fn run_both_binaries(then: &str) -> anyhow::Result<(Workspace, String)> {
    let internal = go_test("lib", "A", &format!("write(\"testdata/a.golden\"); {then}"));
    let external = go_test("lib_test", "B", "write(\"testdata/b.golden\")");
    let ws = workspace(&[
        ("lib/BUILD", WRITES_GOLDEN),
        ("lib/in_test.go", &internal),
        ("lib/ex_test.go", &external),
        ("lib/testdata/a.golden", "old"),
    ])?;
    let err = ws.run("//lib:test_gen").await.err();
    let err = format!("{:#}", err.context("test_gen must fail")?);
    Ok((ws, err))
}

#[tokio::test]
async fn test_gen_runs_both_binaries() -> anyhow::Result<()> {
    require_go!();
    let (ws, err) = run_both_binaries("t.Fatal(\"asked to fail\")").await?;
    assert!(err.contains("asked to fail"), "{err}");
    assert_file(&ws, "lib/testdata/a.golden", Some("new"));
    assert_file(&ws, "lib/testdata/b.golden", Some("new"));

    // `gen` moves no key of the tests themselves. On this workspace since both
    // binaries are built.
    let with_gen = test_keys(&ws).await?;
    ws.write_file("lib/BUILD", "");
    let Workspace { dir, engine, .. } = ws;
    drop(engine);
    let ws = make_workspace(dir)?;
    assert!(ws.run("//lib:test_gen").await.is_err(), "`gen` is gone");
    assert_eq!(test_keys(&ws).await?, with_gen);
    Ok(())
}

/// The cache keys of `//lib`'s two test targets.
async fn test_keys(ws: &Workspace) -> anyhow::Result<[String; 2]> {
    let key = async |addr: &str| -> anyhow::Result<String> {
        let addr = heph::htaddr::parse_addr(addr)?;
        let engine = ws.engine.clone();
        Ok(engine.meta(ws.engine.new_state(), &addr).await?.hashin)
    };
    Ok([
        key("//lib:test@v=host").await?,
        key("//lib:xtest@v=host").await?,
    ])
}

#[tokio::test]
async fn test_gen_writes_nothing_after_a_kill() -> anyhow::Result<()> {
    require_go!();
    let kill = "p, _ := os.FindProcess(os.Getpid()); p.Kill(); for {}";
    let (ws, err) = run_both_binaries(kill).await?;
    assert!(err.contains("137"), "the kill is the exit code: {err}");
    assert_file(&ws, "lib/testdata/a.golden", Some("old"));
    assert_file(&ws, "lib/testdata/b.golden", None);
    Ok(())
}

#[tokio::test]
async fn test_gen_creates_a_literal_file() -> anyhow::Result<()> {
    require_go!();
    let ws = workspace(&[
        (
            "lib/BUILD",
            r#"provider_state(provider = "go", test = {"gen": {"out": ["snap/deep/help.txt"]}})"#,
        ),
        (
            "lib/lib_test.go",
            &go_test("lib", "A", "write(\"snap/deep/help.txt\")"),
        ),
    ])?;
    ws.run("//lib:test_gen").await?;
    assert_file(&ws, "lib/snap/deep/help.txt", Some("new"));
    Ok(())
}

#[tokio::test]
async fn test_gen_leaves_other_files_alone() -> anyhow::Result<()> {
    require_go!();
    let build = format!(
        "target(name = \"data\", driver = \"group\", deps = [glob(\"testdata/*\")], \
         labels = [\"go_test_data\"])\n{WRITES_GOLDEN}\n"
    );
    // Removed first: the test's own copy of its data may be read-only.
    let body = "if err := os.Remove(\"testdata/input.json\"); err != nil { t.Fatal(err) }\n\
                \tfor _, f := range []string{\"testdata/input.json\", \"testdata/new.txt\", \
                \"stray.golden\", \"testdata/a.golden\"} { write(f) }";
    let ws = workspace(&[
        ("lib/BUILD", &build),
        ("lib/lib_test.go", &go_test("lib", "A", body)),
        ("lib/testdata/input.json", "old"),
    ])?;
    ws.run("//lib:test_gen").await?;
    assert_file(&ws, "lib/testdata/a.golden", Some("new"));
    assert_file(&ws, "lib/testdata/input.json", Some("old"));
    assert_file(&ws, "lib/testdata/new.txt", None);
    assert_file(&ws, "lib/stray.golden", None);
    Ok(())
}

// Unescaped, `[slug]` in an output pattern is one letter, and nothing is
// collected. A module of its own, since Go allows no bracket in an import path:
// only the directories above a `go.mod` can have one.
#[tokio::test]
async fn test_gen_in_a_package_with_brackets() -> anyhow::Result<()> {
    require_go!();
    let build = format!(
        "provider_state(provider = \"go\", variants = {{\"host\": \
         {{\"goos\": heph.core.os(), \"goarch\": heph.core.arch()}}}})\n{WRITES_GOLDEN}\n"
    );
    let ws = workspace(&[
        ("app/[slug]/BUILD", &build),
        ("app/[slug]/go.mod", "module example.com/slug\n\ngo 1.21\n"),
        (
            "app/[slug]/lib_test.go",
            &go_test("lib", "A", "write(\"testdata/a.golden\")"),
        ),
        ("app/[slug]/testdata/a.golden", "old"),
    ])?;
    ws.run("//app/[slug]:test_gen").await?;
    assert_file(&ws, "app/[slug]/testdata/a.golden", Some("new"));
    Ok(())
}

#[tokio::test]
async fn a_declared_test_gen_wins() -> anyhow::Result<()> {
    require_go!();
    let build = format!(
        "target(name = \"test_gen\", driver = \"bash\", run = \"echo mine > $OUT\", \
         out = \"mine.txt\")\n{WRITES_GOLDEN}\n"
    );
    let ws = workspace(&[
        ("lib/BUILD", &build),
        (
            "lib/lib_test.go",
            &go_test("lib", "A", "write(\"testdata/a.golden\")"),
        ),
    ])?;
    let result = ws.run("//lib:test_gen").await?;
    assert_eq!(common::artifact_string(&result), "mine\n");
    assert_file(&ws, "lib/testdata/a.golden", None);
    Ok(())
}
