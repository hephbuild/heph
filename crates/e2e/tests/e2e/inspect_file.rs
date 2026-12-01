#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! File → actions end to end (target annotations spec, "File → actions"):
//! `Engine::file_actions` over the real engine, BUILD files and a
//! `FaultProvider`, the resolver behind `heph inspect file` and the LSP's
//! `heph/fileActions`. It builds nothing, finds the file's package, and turns
//! each annotated target's `heph.source` entries into rows or skips.

use crate::common::Workspace;
use hannotations::actions::{FileActions, MAX_TEXT_SKIPPED, Skipped, Source};
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::fault_provider::{FactsFn, FaultProvider, Faults};
use heph::engine::listed::ListedFactsTrust;
use heph::engine::request_state::RequestState;
use heph::engine::{Engine, OutsideRootError};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::ListedFacts;
use heph::htvalue::Value;
use heph::pluginstatictarget::Target;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `heph inspect file <path>` from `cwd`: the file on disk, a fresh request.
async fn inspect(engine: &Arc<Engine>, cwd: &Path, path: &str) -> anyhow::Result<FileActions> {
    inspect_with(engine, engine.new_state(), cwd, path, None).await
}

async fn inspect_with(
    engine: &Arc<Engine>,
    rs: Arc<RequestState>,
    cwd: &Path,
    path: &str,
    buffer: Option<&[u8]>,
) -> anyhow::Result<FileActions> {
    Arc::clone(engine)
        .file_actions(rs, cwd, Path::new(path), buffer)
        .await
}

/// `(addr, action)` of each row, in order.
fn rows(a: &FileActions) -> Vec<(String, &'static str)> {
    a.rows
        .iter()
        .map(|r| (r.addr.clone(), r.action.as_str()))
        .collect()
}

fn reasons(a: &FileActions) -> Vec<&'static str> {
    a.skipped.iter().map(Skipped::reason).collect()
}

/// A `bash` target whose `annotations` are `{"heph.source": <source>}`.
fn annotated(name: &str, source: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "bash", run = "true", out = "o.txt", annotations = {{"heph.source": {source}}})
"#
    )
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

/// A `heph.source` entry with `action` and `files`.
pub(crate) fn entry(action: &str, files: &[&str]) -> Value {
    Value::Map(HashMap::from([
        ("action".to_string(), s(action)),
        (
            "files".to_string(),
            Value::List(files.iter().map(|f| s(f)).collect()),
        ),
    ]))
}

pub(crate) fn source_annotations(v: Value) -> BTreeMap<String, Value> {
    BTreeMap::from([("heph.source".to_string(), v)])
}

/// `bash`, counting every `parse` (a def, so a hash) and every `run`.
pub(crate) struct Counted {
    bash: heph::pluginexec::Driver,
    parses: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ManagedDriver for Counted {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "counted".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        self.parses.fetch_add(1, Ordering::SeqCst);
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

pub(crate) fn counted(addr: &str) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "counted".to_string(),
        run: Some("echo ok > $OUT".to_string()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
        ..Default::default()
    }
}

/// A workspace over one `FaultProvider` and the counting driver.
pub(crate) struct Faulty {
    pub(crate) ws: htestkit::Workspace,
    pub(crate) gets: Arc<heph::engine::fault_provider::GetLog>,
    pub(crate) parses: Arc<AtomicUsize>,
    pub(crate) runs: Arc<AtomicUsize>,
}

pub(crate) fn faulty(targets: Vec<Target>, faults: Faults) -> anyhow::Result<Faulty> {
    let provider = FaultProvider::new(targets, faults)?;
    let gets = provider.gets();
    let parses = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(Counted {
            bash: heph::pluginexec::Driver::new_bash().with_host_path(),
            parses: Arc::clone(&parses),
            runs: Arc::clone(&runs),
        }))
        .build()?;
    Ok(Faulty {
        ws,
        gets,
        parses,
        runs,
    })
}

fn got(f: &Faulty) -> Vec<String> {
    let mut v: Vec<String> = f.gets.addrs().iter().map(Addr::format).collect();
    v.sort();
    v
}

/// I3, D7: resolving a file lists its package and `get`s only the targets
/// whose listing carries `heph.source` or leaves annotation keys unknown —
/// never a listed No, never a target of another package — and computes no
/// def (so no hash) and runs no driver.
#[tokio::test]
async fn inspect_file_builds_nothing() -> anyhow::Result<()> {
    let f = faulty(
        vec![
            counted("//p:src"),
            counted("//p:bare"),
            counted("//p:open"),
            counted("//q:src"),
        ],
        Faults {
            listed_facts: Some(FactsFn::new(|a, _| match a.name.as_str() {
                "src" => Some(ListedFacts::default().with_annotation_keys(["heph.source"])),
                "bare" => Some(ListedFacts::default().with_annotation_keys(Vec::<String>::new())),
                _ => None,
            })),
            annotations: vec![
                (
                    parse_addr("//p:src")?,
                    source_annotations(entry("test", &["*.go"])),
                ),
                (
                    parse_addr("//p:open")?,
                    source_annotations(entry("run", &["*.go"])),
                ),
                (
                    parse_addr("//q:src")?,
                    source_annotations(entry("test", &["*.go"])),
                ),
            ],
            ..Default::default()
        },
    )?;
    let root = f.ws.dir.path();
    f.ws.write_file("p/x.go", "package p\n");

    let a = inspect(&f.ws.engine, root, "p/x.go").await?;
    assert_eq!(
        rows(&a),
        [
            ("//p:src".to_string(), "test"),
            ("//p:open".to_string(), "run")
        ]
    );
    assert_eq!(
        got(&f),
        ["//p:open", "//p:src"],
        "only the annotated or unknown"
    );
    // `//p:open` was listed with its keys unknown: the package reports it.
    assert_eq!(reasons(&a), ["no_listed_facts"]);
    assert_eq!(f.parses.load(Ordering::SeqCst), 0, "no def, so no hash");
    assert_eq!(f.runs.load(Ordering::SeqCst), 0, "no driver ran");
    Ok(())
}

/// The file's package and the package-less directories under it answer; a
/// sibling package with the same glob does not; a file outside the root is
/// refused; rows sort file-level first, then by line, then test < run <
/// debug, then address.
#[tokio::test]
async fn inspect_file_resolution() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "go",
        &[
            annotated("t", r#"{"action": "test", "files": ["*_test.go"]}"#),
            annotated("sub", r#"{"action": "run", "files": ["sub/*.go"]}"#),
        ]
        .concat(),
    );
    ws.write_build_file(
        "other",
        &[
            annotated("t", r#"{"action": "test", "files": ["*_test.go"]}"#),
            annotated("sub", r#"{"action": "run", "files": ["sub/*.go"]}"#),
        ]
        .concat(),
    );
    ws.write_file("go/a_test.go", "package go\n");
    // `go/sub` has no BUILD file: `//go` holds it.
    ws.write_file("go/sub/a.go", "package sub\n");
    ws.write_file("other/sub/a.go", "package sub\n");
    let engine = ws.reopen()?;
    let root = ws.dir.path();

    let a = inspect(&engine, root, "go/a_test.go").await?;
    assert_eq!(rows(&a), [("//go:t".to_string(), "test")]);
    assert_eq!(reasons(&a), ["glob_miss"]);

    let a = inspect(&engine, root, "go/sub/a.go").await?;
    assert_eq!(rows(&a), [("//go:sub".to_string(), "run")]);
    assert_eq!(a.rows[0].command, ["heph", "run", "--force", "//go:sub"]);
    // Only `//go`'s entries are candidates: the sibling's identical glob
    // never shows up, not even as a miss.
    assert_eq!(
        a.skipped,
        [Skipped::GlobMiss {
            addr: "//go:t".to_string(),
            path: "sub/a.go".to_string(),
            files: vec!["*_test.go".to_string()],
        }]
    );

    let outside = tempfile::tempdir()?;
    let stray = outside.path().join("x.go");
    std::fs::write(&stray, "package x\n")?;
    let stray = stray.to_str().expect("utf-8 tempdir").to_string();
    let err = inspect(&engine, root, &stray)
        .await
        .expect_err("outside the root");
    assert!(err.downcast_ref::<OutsideRootError>().is_some(), "{err:#}");

    // Order. Lines: TestEarly on 1, TestLate on 4.
    ws.write_build_file(
        "o",
        &[
            annotated(
                "sym_late",
                r#"{"action": "test", "scope": "symbols", "files": ["*.go"], "symbols": {"pattern": r"^func (TestLate)\(", "args": ["{symbol}"]}}"#,
            ),
            annotated(
                "sym_early",
                r#"{"action": "debug", "scope": "symbols", "files": ["*.go"], "symbols": {"pattern": r"^func (TestEarly)\(", "args": ["{symbol}"]}, "debug": {"protocol": "delve"}}"#,
            ),
            annotated("z_test", r#"{"action": "test", "files": ["*.go"]}"#),
            annotated("a_debug", r#"{"action": "debug", "files": ["*.go"], "debug": {"protocol": "delve"}}"#),
            annotated("b_run", r#"{"action": "run", "files": ["*.go"]}"#),
            // Two entries of one target: entry order breaks the tie.
            annotated(
                "a_test",
                r#"[{"action": "test", "label": "second", "files": ["*.go"]}, {"action": "test", "label": "third", "files": ["*.go"]}]"#,
            ),
        ]
        .concat(),
    );
    ws.write_file(
        "o/o_test.go",
        "package o\nfunc TestEarly(t *testing.T) {}\n\n\nfunc TestLate(t *testing.T) {}\n",
    );
    let engine = ws.reopen()?;
    let a = inspect(&engine, root, "o/o_test.go").await?;
    let order: Vec<(String, &str, String)> = a
        .rows
        .iter()
        .map(|r| (r.addr.clone(), r.action.as_str(), r.label.clone()))
        .collect();
    let want = [
        ("//o:a_test", "test", "second"),
        ("//o:a_test", "test", "third"),
        ("//o:z_test", "test", "test"),
        ("//o:b_run", "run", "run"),
        ("//o:a_debug", "debug", "debug"),
        ("//o:sym_early", "debug", "debug"),
        ("//o:sym_late", "test", "test"),
    ]
    .map(|(a, b, c)| (a.to_string(), b, c.to_string()));
    assert_eq!(order, want);
    assert_eq!(a.rows[5].symbols[0].line, 1);
    assert_eq!(a.rows[6].symbols[0].line, 4);
    assert!(a.skipped.is_empty(), "{:?}", a.skipped);
    Ok(())
}

/// The owning package is the nearest one that lists a target. The buildfile
/// provider lists every ancestor of a BUILD directory as a package, so with
/// `go/BUILD` and `go/a/b/BUILD`, `//go/a` is listed but empty: `go/a/x.go`
/// walks past it to `//go`, whose `**/*.go` matches. A package that does
/// declare a target stops the walk: `//go`'s glob never reaches into it.
/// And a file whose ancestors list no target (the root and `//other` are
/// empty) has no package, though BUILD files exist.
#[tokio::test]
async fn inspect_file_skips_empty_intermediate_packages() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "go",
        &annotated("all", r#"{"action": "test", "files": ["**/*.go"]}"#),
    );
    ws.write_build_file(
        "go/a/b",
        &annotated("b", r#"{"action": "run", "files": ["*.go"]}"#),
    );
    ws.write_build_file("other/deep", "");
    ws.write_file("go/a/x.go", "package a\n");
    ws.write_file("go/a/b/y.go", "package b\n");
    ws.write_file("other/z.go", "package other\n");
    let engine = ws.reopen()?;
    let root = ws.dir.path();

    let a = inspect(&engine, root, "go/a/x.go").await?;
    assert_eq!(rows(&a), [("//go:all".to_string(), "test")]);
    assert!(a.skipped.is_empty(), "{:?}", a.skipped);

    // `//go/a/b` declares a target: it owns `y.go`, and `//go:all` is not
    // a candidate, not even as a miss.
    let a = inspect(&engine, root, "go/a/b/y.go").await?;
    assert_eq!(rows(&a), [("//go/a/b:b".to_string(), "run")]);
    assert!(a.skipped.is_empty(), "{:?}", a.skipped);

    let a = inspect(&engine, root, "other/z.go").await?;
    assert_eq!(
        a.skipped,
        [Skipped::NoPackage {
            path: "other/z.go".to_string()
        }]
    );

    // A child that declares only an unannotated target still owns the file:
    // `no_annotated_targets` names it, and `//go`'s glob stops there.
    ws.write_build_file(
        "go/a",
        r#"target(name = "t", driver = "bash", run = "true", out = "o.txt")
"#,
    );
    let engine = ws.reopen()?;
    let a = inspect(&engine, root, "go/a/x.go").await?;
    assert!(a.rows.is_empty(), "{:?}", a.rows);
    assert_eq!(
        a.skipped,
        [Skipped::NoAnnotatedTargets {
            package: "//go/a".to_string()
        }]
    );
    Ok(())
}

/// The spec's path table (`inspect_file_paths`), but for the `file://` URI
/// row, which is the LSP's (PR 3). A CLI path relative to a subdirectory is
/// the `cwd` argument, not a `chdir`.
#[tokio::test]
async fn inspect_file_paths() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let root = ws.dir.path().to_path_buf();
    let escaped = hbuiltins::pluginfs::escape("a[1]{x}*.go");
    ws.write_build_file(
        "go",
        &[
            annotated("deep", r#"{"action": "test", "files": ["**/*.go"]}"#),
            annotated("case", r#"{"action": "test", "files": ["charge_test.go"]}"#),
            annotated(
                "literal",
                &format!(r#"{{"action": "run", "files": [r"{escaped}"]}}"#),
            ),
            annotated("alt", r#"{"action": "run", "files": ["{alpha,beta}.txt"]}"#),
        ]
        .concat(),
    );
    ws.write_build_file(
        "js",
        &[
            annotated("js", r#"{"action": "test", "files": ["*.js"]}"#),
            r#"target(name = "g", driver = "bash", run = "true", srcs = heph.fs.glob("*.js"))
"#
            .to_string(),
        ]
        .concat(),
    );
    ws.write_build_file(
        "",
        &annotated(
            "root",
            r#"{"action": "run", "files": ["root.txt"], "args": ["{file}", "{package_dir}"]}"#,
        ),
    );
    ws.write_build_file(
        "par",
        &annotated("par", r#"{"action": "test", "files": ["**/*.go"]}"#),
    );
    ws.write_build_file(
        "par/child",
        &annotated("child", r#"{"action": "test", "files": ["*.go"]}"#),
    );
    for f in [
        "go/a/b/c.go",
        "go/payments/charge_test.go",
        "go/Charge_test.go",
        "go/a[1]{x}*.go",
        "go/a1x.go",
        "go/alpha.txt",
        "go/beta.txt",
        "go/gamma.txt",
        "go/real/link_me.go",
        "js/.hidden.js",
        "js/visible.js",
        "root.txt",
        "par/child/x.go",
    ] {
        ws.write_file(f, "package x\n");
    }
    std::os::unix::fs::symlink("real", root.join("go/linked"))?;
    let outside = tempfile::tempdir()?;
    std::fs::write(outside.path().join("out.go"), "package out\n")?;
    std::os::unix::fs::symlink(outside.path(), root.join("go/escape"))?;
    std::os::unix::fs::symlink(outside.path().join("out.go"), root.join("go/out.go"))?;
    let engine = ws.reopen()?;
    let addrs =
        |a: &FileActions| -> Vec<String> { a.rows.iter().map(|r| r.addr.clone()).collect() };

    // A nested file against `**/*.go`.
    let a = inspect(&engine, &root, "go/a/b/c.go").await?;
    assert_eq!(addrs(&a), ["//go:deep"]);

    // A dotfile against `*.js`: the same answer as `heph.fs.glob`.
    let spec = ws.get_spec("//js:g").await?;
    let globbed: Vec<&str> = match spec.spec.config.get("srcs") {
        Some(Value::List(l)) => l
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
            .collect(),
        other => panic!("srcs: {other:?}"),
    };
    assert!(globbed.contains(&"visible.js"), "{globbed:?}");
    let a = inspect(&engine, &root, "js/.hidden.js").await?;
    assert_eq!(
        addrs(&a) == ["//js:js"],
        globbed.contains(&".hidden.js"),
        "{globbed:?} vs {a:?}"
    );

    // A file in the root package.
    let a = inspect(&engine, &root, "root.txt").await?;
    assert_eq!(addrs(&a), ["//:root"]);
    assert_eq!(
        a.rows[0].command,
        ["heph", "run", "--force", "//:root", "--", "root.txt", "."]
    );

    // Under a symlinked subdirectory: the path as written, inside the
    // workspace.
    let a = inspect(&engine, &root, "go/linked/link_me.go").await?;
    assert_eq!(addrs(&a), ["//go:deep"]);
    // A symlinked workspace root: through an alias of the root, and through
    // its canonical path (on macOS the tempdir itself is under the `/var`
    // symlink, so `root` and the canonical root are two spellings).
    let want = inspect(&engine, &root, "go/payments/charge_test.go").await?;
    let aliases = tempfile::tempdir()?;
    let alias = aliases.path().join("ws");
    std::os::unix::fs::symlink(&root, &alias)?;
    assert_eq!(
        inspect(&engine, &alias, "go/payments/charge_test.go").await?,
        want
    );
    let canon = root.canonicalize()?;
    let abs = canon.join("go/payments/charge_test.go");
    assert_eq!(
        inspect(&engine, Path::new("/"), abs.to_str().expect("utf-8")).await?,
        want
    );

    // A symlink inside the workspace pointing outside the root.
    for p in ["go/escape/out.go", "go/out.go"] {
        let err = inspect(&engine, &root, p).await.expect_err(p);
        assert!(
            err.downcast_ref::<OutsideRootError>().is_some(),
            "{p}: {err:#}"
        );
    }

    // Case-sensitive everywhere: `charge_test.go` does not match
    // `Charge_test.go`, on APFS as on ext4.
    let a = inspect(&engine, &root, "go/Charge_test.go").await?;
    assert_eq!(addrs(&a), ["//go:deep"]);
    assert!(
        a.skipped.contains(&Skipped::GlobMiss {
            addr: "//go:case".to_string(),
            path: "Charge_test.go".to_string(),
            files: vec!["charge_test.go".to_string()],
        }),
        "{:?}",
        a.skipped
    );

    // Metacharacters in a file name, against the escaped literal: that file
    // only, never as a pattern.
    let a = inspect(&engine, &root, "go/a[1]{x}*.go").await?;
    assert_eq!(addrs(&a), ["//go:deep", "//go:literal"]);
    let a = inspect(&engine, &root, "go/a1x.go").await?;
    assert_eq!(addrs(&a), ["//go:deep"]);

    // `{a,b}` alternatives.
    for (f, want) in [
        ("go/alpha.txt", true),
        ("go/beta.txt", true),
        ("go/gamma.txt", false),
    ] {
        let a = inspect(&engine, &root, f).await?;
        assert_eq!(addrs(&a) == ["//go:alt"], want, "{f}: {a:?}");
    }

    // A parent's `**/*.go` stops at the child package's boundary.
    let a = inspect(&engine, &root, "par/child/x.go").await?;
    assert_eq!(addrs(&a), ["//par/child:child"]);
    assert!(a.skipped.is_empty(), "{:?}", a.skipped);

    // Relative to a subdirectory cwd: the same file as root-relative.
    assert_eq!(
        inspect(&engine, &root.join("go"), "payments/charge_test.go").await?,
        want
    );
    assert_eq!(
        inspect(
            &engine,
            &root.join("go/payments"),
            "../payments/./charge_test.go"
        )
        .await?,
        want
    );

    // A non-UTF-8 path: refused, naming it.
    {
        use std::os::unix::ffi::OsStrExt as _;
        let p = Path::new(std::ffi::OsStr::from_bytes(b"go/\xffbad.go"));
        let err = Arc::clone(&engine)
            .file_actions(engine.new_state(), &root, p, None)
            .await
            .expect_err("non-UTF-8");
        let msg = format!("{err:#}");
        assert!(msg.contains("bad.go") && msg.contains("UTF-8"), "{msg}");
    }

    // An unsaved buffer whose file is not on disk: the LSP resolves it from
    // the buffer; the CLI refuses it, naming the path.
    let a = inspect_with(
        &engine,
        engine.new_state(),
        &root,
        "go/unsaved.go",
        Some(b"package go\n"),
    )
    .await?;
    assert_eq!(addrs(&a), ["//go:deep"]);
    assert_eq!(a.rows[0].source, Source::Buffer);
    let err = inspect(&engine, &root, "go/unsaved.go")
        .await
        .expect_err("not on disk");
    assert!(format!("{err:#}").contains("go/unsaved.go"), "{err:#}");
    Ok(())
}

/// Every `skipped` reason from a fixture of its own, and `--explain` prints
/// each.
#[tokio::test]
async fn inspect_file_skipped_reasons() -> anyhow::Result<()> {
    let mut seen: Vec<(FileActions, String)> = Vec::new();

    // `no_package`: no package that lists a target holds the file. Here no
    // BUILD file at all; `inspect_file_skips_empty_intermediate_packages`
    // has the case with BUILD files elsewhere.
    let ws = Workspace::new();
    ws.write_file("orphan/x.go", "package x\n");
    let root = ws.dir.path().to_path_buf();
    let a = inspect(&ws.reopen()?, &root, "orphan/x.go").await?;
    assert_eq!(
        a.skipped,
        [Skipped::NoPackage {
            path: "orphan/x.go".to_string()
        }]
    );
    seen.push((a, "orphan/x.go".to_string()));

    // The rest, one package each.
    let unknown_field = r#"[{"action": "test", "files": ["*.go"], "added_in_heph_9": True}, {"action": "run", "files": ["*.go"]}]"#;
    let re = |extra: &str| {
        format!(
            r#"{{"action": "test", "files": ["*.go"]{extra}, "symbols": {{"pattern": r"^func (Test\w+)\(", "args": ["{{symbol}}"]}}}}"#
        )
    };
    ws.write_build_file(
        "plain",
        r#"target(name = "t", driver = "bash", run = "true", out = "o.txt")
"#,
    );
    ws.write_build_file(
        "skips",
        &[
            annotated("invalid", unknown_field),
            annotated("miss", r#"{"action": "test", "files": ["*.ts"]}"#),
            annotated("filtered", &re(r#", "scope": "symbols""#)),
            annotated(
                "nosym",
                &re(r#", "scope": "file", "args": ["-run", "{file_symbols_re}"]"#),
            ),
        ]
        .concat(),
    );
    ws.write_build_file(
        "big",
        &[
            annotated(
                "re",
                &re(r#", "scope": "file", "args": ["-run", "{file_symbols_re}"]"#),
            ),
            annotated("huge", &re("")),
        ]
        .concat(),
    );
    ws.write_file("plain/x.go", "package plain\n");
    ws.write_file("skips/x.go", "package skips\n");
    // 400 distinct 100-byte names: `{file_symbols_re}` is over 32 KiB.
    let many: String = (0..400)
        .map(|i| format!("func Test{i:0>96}(t *testing.T) {{}}\n"))
        .collect();
    ws.write_file("big/many_test.go", &many);
    // Over the 8 MiB scan cap.
    let huge = format!(
        "func TestHuge(t *testing.T) {{}}\n{}",
        "// padding\n".repeat(800 * 1024)
    );
    ws.write_file("big/huge_test.go", &huge);
    let engine = ws.reopen()?;

    let a = inspect(&engine, &root, "plain/x.go").await?;
    assert_eq!(
        a.skipped,
        [Skipped::NoAnnotatedTargets {
            package: "//plain".to_string()
        }]
    );
    seen.push((a, "plain/x.go".to_string()));

    let a = inspect(&engine, &root, "skips/x.go").await?;
    // The invalid entry is skipped; its valid sibling still makes a row.
    assert_eq!(rows(&a), [("//skips:invalid".to_string(), "run")]);
    assert_eq!(
        reasons(&a),
        ["scope_filtered", "invalid_entry", "glob_miss", "no_symbols"]
    );
    match &a.skipped[1] {
        Skipped::InvalidEntry { addr, error } => {
            assert_eq!(addr, "//skips:invalid");
            assert!(error.contains("added_in_heph_9"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    seen.push((a, "skips/x.go".to_string()));

    let a = inspect(&engine, &root, "big/many_test.go").await?;
    assert!(
        a.skipped.contains(&Skipped::SymbolsReTooLong {
            addr: "//big:re".to_string(),
            cap: 32 * 1024
        }),
        "{:?}",
        a.skipped
    );
    // `//big:huge` (scope both) gets all 400 symbol buttons.
    assert_eq!(rows(&a), [("//big:huge".to_string(), "test")]);
    assert_eq!(a.rows[0].symbols.len(), 400);
    seen.push((a, "big/many_test.go".to_string()));

    let a = inspect(&engine, &root, "big/huge_test.go").await?;
    // Not scanned: `//big:re` needs the scan for its file button and is
    // dropped; `//big:huge` keeps its file button, with no symbol buttons.
    assert_eq!(rows(&a), [("//big:huge".to_string(), "test")]);
    assert!(a.rows[0].symbols.is_empty());
    assert_eq!(
        a.skipped,
        [Skipped::FileTooLarge {
            path: "big/huge_test.go".to_string(),
            cap: 8 * 1024 * 1024
        }]
    );
    seen.push((a, "big/huge_test.go".to_string()));

    // `no_listed_facts`, from an old-ABI listing (no facts at all), and an
    // invalid entry a plugin declared: skipped, the file still resolves.
    let f = faulty(
        vec![counted("//p:a"), counted("//p:bad"), counted("//p:none")],
        Faults {
            facts_unknown: true,
            annotations: vec![
                (
                    parse_addr("//p:a")?,
                    source_annotations(entry("test", &["*.go"])),
                ),
                (
                    parse_addr("//p:bad")?,
                    source_annotations(entry("explode", &["*.go"])),
                ),
            ],
            ..Default::default()
        },
    )?;
    f.ws.write_file("p/x.go", "package p\n");
    let a = inspect(&f.ws.engine, f.ws.dir.path(), "p/x.go").await?;
    assert_eq!(rows(&a), [("//p:a".to_string(), "test")]);
    assert_eq!(reasons(&a), ["no_listed_facts", "invalid_entry"]);
    assert_eq!(got(&f), ["//p:a", "//p:bad", "//p:none"]);
    seen.push((a, "p/x.go".to_string()));

    // `no_listed_facts` from `HEPH_NO_LISTED_FACTS=1`: an honest listing,
    // ignored.
    ws.write_build_file(
        "lf",
        &annotated("t", r#"{"action": "test", "files": ["*.go"]}"#),
    );
    ws.write_file("lf/x.go", "package lf\n");
    let engine = ws.reopen()?;
    let a = inspect(&engine, &root, "lf/x.go").await?;
    assert!(a.skipped.is_empty(), "trusted: {:?}", a.skipped);
    let a = inspect_with(
        &engine,
        engine.new_state_with_listed_facts_trust(ListedFactsTrust::Ignore),
        &root,
        "lf/x.go",
        None,
    )
    .await?;
    assert_eq!(rows(&a), [("//lf:t".to_string(), "test")]);
    assert_eq!(
        a.skipped,
        [Skipped::NoListedFacts {
            package: "//lf".to_string()
        }]
    );
    seen.push((a, "lf/x.go".to_string()));

    let mut all: Vec<&str> = seen.iter().flat_map(|(a, _)| reasons(a)).collect();
    all.sort_unstable();
    all.dedup();
    assert_eq!(
        all,
        [
            "file_too_large",
            "glob_miss",
            "invalid_entry",
            "no_annotated_targets",
            "no_listed_facts",
            "no_package",
            "no_symbols",
            "scope_filtered",
            "symbols_re_too_long",
        ]
    );
    // `--explain` prints every reason, with its line.
    for (a, path) in &seen {
        let text = a.text(path, true).to_string();
        for s in &a.skipped {
            let line = format!("  {}  {}", s.reason(), s.describe());
            assert!(text.contains(&line), "{line:?} not in\n{text}");
        }
        // Without it, none.
        assert!(!a.text(path, false).to_string().contains("skipped:"));
    }
    Ok(())
}

/// D25: with 25 skipped candidates the text prints 20 and `5 more`; the
/// struct (`--json`) holds all 25.
#[tokio::test]
async fn inspect_file_text_caps_skipped() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let build: String = (0..25)
        .map(|i| {
            annotated(
                &format!("t{i:02}"),
                r#"{"action": "test", "files": ["*.ts"]}"#,
            )
        })
        .collect();
    ws.write_build_file("p", &build);
    ws.write_file("p/x.go", "package p\n");
    let a = inspect(&ws.reopen()?, ws.dir.path(), "p/x.go").await?;
    assert!(a.rows.is_empty());
    assert_eq!(a.skipped.len(), 25);
    assert!(a.skipped.iter().all(|s| s.reason() == "glob_miss"));
    let json = serde_json::to_value(&a)?;
    assert_eq!(json["skipped"].as_array().map(Vec::len), Some(25));

    let text = a.text("p/x.go", true).to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("  glob_miss  "))
            .count(),
        MAX_TEXT_SKIPPED
    );
    assert_eq!(lines.last(), Some(&"  5 more"), "{text}");
    // The first 20, in order.
    assert!(lines.iter().any(|l| l.contains("//p:t19")));
    assert!(!lines.iter().any(|l| l.contains("//p:t20")));
    Ok(())
}

/// Each row field's value (D24, D26).
#[tokio::test]
async fn inspect_file_row_values() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &annotated(
            "t",
            r#"[
    {"action": "run", "files": ["main.go"]},
    {"action": "debug", "label": "attach", "files": ["main.go"],
     "args": ["{file}", "127.0.0.1:{port}", "two words", "it's", "$HOME", "{package_dir}"],
     "env": {"Z_LAST": "z", "A_FIRST": "--inspect={port}", "M_MID": "{file}"},
     "debug": {"protocol": "delve", "path_map": [{"from": "/sandbox", "to": "{workspace}/{package_dir}"}]}},
    {"action": "test", "files": ["main.go"],
     "symbols": {"pattern": r"^func (Test\w+)\(", "args": ["-run", "^{symbol_re}$"]}},
]"#,
        ),
    );
    ws.write_file(
        "p/main.go",
        "package main\n\nfunc TestA_b(t *testing.T) {}\n",
    );
    let engine = ws.reopen()?;
    let workspace = ws.dir.path().to_str().expect("utf-8").to_string();
    let a = inspect(&engine, ws.dir.path(), "p/main.go").await?;
    assert!(a.skipped.is_empty(), "{:?}", a.skipped);
    assert_eq!(
        serde_json::to_value(&a)?,
        json!({
            "rows": [
                {
                    "addr": "//p:t",
                    "action": "test",
                    "label": "test",
                    "scope": "both",
                    "source": "disk",
                    "command": ["heph", "run", "--force", "//p:t"],
                    "port_slots": [],
                    "command_text": "heph run --force //p:t",
                    "env": {},
                    "debug": null,
                    "truncated": false,
                    "symbols": [{
                        "name": "TestA_b",
                        "line": 2,
                        "label": "test",
                        "command": ["heph", "run", "--force", "//p:t", "--", "-run", "^TestA_b$"],
                        "port_slots": [],
                        "command_text": "heph run --force //p:t -- -run '^TestA_b$'",
                    }],
                },
                {
                    "addr": "//p:t",
                    "action": "run",
                    "label": "run",
                    "scope": "file",
                    "source": "disk",
                    "command": ["heph", "run", "--force", "//p:t"],
                    "port_slots": [],
                    "command_text": "heph run --force //p:t",
                    "env": {},
                    "debug": null,
                    "truncated": false,
                    "symbols": [],
                },
                {
                    "addr": "//p:t",
                    "action": "debug",
                    "label": "attach",
                    "scope": "file",
                    "source": "disk",
                    "command": [
                        "heph", "run",
                        "--env", "A_FIRST=--inspect={port}",
                        "--env", "M_MID=main.go",
                        "--env", "Z_LAST=z",
                        "//p:t", "--",
                        "main.go", "127.0.0.1:{port}", "two words", "it's", "$HOME", "p",
                    ],
                    "port_slots": [3, 11],
                    "command_text": "heph run --env 'A_FIRST=--inspect={port}' --env M_MID=main.go --env Z_LAST=z //p:t -- main.go '127.0.0.1:{port}' 'two words' 'it'\\''s' '$HOME' p",
                    "env": {"A_FIRST": "--inspect={port}", "M_MID": "main.go", "Z_LAST": "z"},
                    "debug": {
                        "protocol": "delve",
                        "transport": "tcp",
                        "path_map": [{"from": "/sandbox", "to": format!("{workspace}/p")}],
                    },
                    "truncated": false,
                    "symbols": [],
                },
            ],
            "skipped": [],
        })
    );
    // From an editor buffer, `source` says so.
    let b = inspect_with(
        &engine,
        engine.new_state(),
        ws.dir.path(),
        "p/main.go",
        Some(b"package main\n\nfunc TestA_b(t *testing.T) {}\n"),
    )
    .await?;
    assert!(b.rows.iter().all(|r| r.source == Source::Buffer));
    Ok(())
}

/// Buffer vs disk parity: one file with mixed `\n`, `\r\n` and `\r`. Every
/// symbol gets the same line from the buffer and from disk, and that line
/// is the one an LSP client shows (each of the three ends a line).
#[tokio::test]
async fn inspect_file_buffer_disk_parity() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &annotated(
            "t",
            r#"{"action": "test", "files": ["*.go"], "symbols": {"pattern": r"^func (Test\w+)\(", "args": ["{symbol}"]}}"#,
        ),
    );
    let text =
        "\u{feff}func TestA(t)\r\nfunc TestB(t)\rfunc TestC(t)\n\r\nfunc TestD(t)\r\rfunc TestE(t)";
    ws.write_file("p/x_test.go", text);
    let engine = ws.reopen()?;
    let disk = inspect(&engine, ws.dir.path(), "p/x_test.go").await?;
    let buffer = inspect_with(
        &engine,
        engine.new_state(),
        ws.dir.path(),
        "p/x_test.go",
        Some(text.as_bytes()),
    )
    .await?;
    let symbols = |a: &FileActions| -> Vec<(String, u32)> {
        a.rows[0]
            .symbols
            .iter()
            .map(|s| (s.name.clone(), s.line))
            .collect()
    };
    let want: Vec<(String, u32)> = [
        ("TestA", 0),
        ("TestB", 1),
        ("TestC", 2),
        ("TestD", 4),
        ("TestE", 6),
    ]
    .map(|(n, l)| (n.to_string(), l))
    .into();
    assert_eq!(symbols(&disk), want);
    assert_eq!(symbols(&buffer), want);
    // Apart from `source`, the two are the same answer.
    assert_eq!(disk.rows[0].source, Source::Disk);
    assert_eq!(buffer.rows[0].source, Source::Buffer);
    let mut as_disk = buffer.clone();
    for r in &mut as_disk.rows {
        r.source = Source::Disk;
    }
    assert_eq!(as_disk, disk);
    Ok(())
}

/// The spec's examples 2–5, verbatim, evaluate and resolve; their rows are
/// snapshotted. Example 3 and 5 are bare snippets: they go in a BUILD file of
/// the package their deps name.
#[tokio::test]
async fn examples_evaluate_and_resolve() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Example 2: TypeScript with vitest, a project macro.
    ws.write_file(
        "tools/js/vitest.star",
        r##"# tools/js/vitest.star
_TEST_FN = r"^\s*(?:it|test|describe)(?:\.only|\.skip|\.each\([^)]*\))?\(\s*['\"`]([^'\"`]+)"
_VITEST = '"$SRC_node/bin/node" node_modules/vitest/vitest.mjs run'

def vitest(name = "test", files = ["src/**/*.test.ts"], deps = {}):
    deps = dict(deps, node = "//tools/js:node")

    # CI: cached and sandboxed. A passing suite is a cache hit until its inputs change.
    target(
        name = name,
        driver = "bash",
        deps = deps,
        run = _VITEST,
        labels = ["test"],
        annotations = {"heph.source": {"action": "test", "label": "vitest (cached)", "files": files}},
    )

    # IDE: never cached, takes args, runs in your tree so the debugger sees your paths.
    target(
        name = name + "_ide",
        driver = "bash",
        entrypoint = True, args = True, workdir = "tree_package",
        labels = ["ide"],
        deps = deps,
        run = _VITEST + ' "$@"',
        annotations = {"heph.source": [
            {"action": "test", "scope": "symbols", "files": files,
             "symbols": {"label": "run", "pattern": _TEST_FN,
                         "args": ["{file}", "-t", "{symbol_re}"]}},
            {"action": "debug", "files": files,
             "args": ["{file}", "--no-file-parallelism"],
             "symbols": {"label": "debug", "pattern": _TEST_FN,
                         "args": ["{file}", "-t", "{symbol_re}", "--no-file-parallelism"]},
             "env": {"NODE_OPTIONS": "--inspect-brk=127.0.0.1:{port}"},   # sent as heph run --env
             "debug": {"protocol": "v8-inspector"}},
        ]},
    )
"##,
    );
    ws.write_build_file(
        "web/checkout",
        // The spec writes the load as `//tools/js:vitest.star`; heph's loader
        // takes a path, `//tools/js/vitest.star`.
        r#"# web/checkout/BUILD
load("//tools/js/vitest.star", "vitest")
vitest()
"#,
    );
    ws.write_file(
        "web/checkout/src/cart.test.ts",
        "import { describe, it } from \"vitest\";\n\ndescribe(\"cart\", () => {\n  it(\"adds an item\", () => {});\n  it.each([1, 2])(\"charges %i\", (n) => {});\n});\n",
    );
    // Example 3: Python with pytest.
    ws.write_build_file(
        "payments/py",
        r#"_PY_TEST = r"^def (test_\w+)\("
_DEBUGPY = ["-m", "debugpy", "--listen", "127.0.0.1:{port}", "--wait-for-client"]

# CI: cached
target(
    name = "pytest",
    driver = "bash",
    deps = {"py": "//tools/python:venv", "src": "//payments/py:src"},
    run = '"$SRC_py/bin/python" -m pytest tests/',
    labels = ["test"],
    annotations = {"heph.source": {"action": "test", "label": "pytest (cached)",
                                   "files": ["tests/test_*.py"]}},
)

# IDE: the interpreter, uncached; the annotation decides pytest or pytest under debugpy
target(
    name = "pytest_ide",
    driver = "bash",
    entrypoint = True, args = True, workdir = "tree_package",
    labels = ["ide"],
    deps = {"py": "//tools/python:venv"},
    run = '"$SRC_py/bin/python" "$@"',
    annotations = {"heph.source": [
        {"action": "test", "scope": "symbols", "files": ["tests/test_*.py"],
         "symbols": {"pattern": _PY_TEST, "args": ["-m", "pytest", "{file}::{symbol}"]}},
        {"action": "debug", "files": ["tests/test_*.py"],
         "args": _DEBUGPY + ["-m", "pytest", "{file}"],
         "symbols": {"pattern": _PY_TEST,
                     "args": _DEBUGPY + ["-m", "pytest", "{file}::{symbol}"]},
         "debug": {"protocol": "debugpy"}},
    ]},
)
"#,
    );
    ws.write_file(
        "payments/py/tests/test_charge.py",
        "import pytest\n\ndef test_charge():\n    assert True\n\nclass TestRefunds:\n    def test_partial(self):\n        assert True\n\ndef test_refund():\n    assert True\n",
    );
    // Example 4: a program, a run button on `main.go`.
    ws.write_build_file(
        "cmd/server",
        r#"# cmd/server/BUILD
target(
    name = "dev",
    driver = "exec",
    entrypoint = True, args = True, workdir = "tree_root",
    run = ["${src://cmd/server:bin}", "--config", "dev.yaml"],
    annotations = {"heph.source": {"action": "run", "label": "run server", "files": ["main.go"]}},
)
"#,
    );
    ws.write_file("cmd/server/main.go", "package main\n\nfunc main() {}\n");
    // Example 5: anything else.
    ws.write_build_file(
        "db",
        r#"target(
    name = "migrate",
    driver = "bash", entrypoint = True, args = True, workdir = "tree_package",
    run = './migrate.sh "$@"',
    annotations = {
        "heph.source": {"action": "run", "files": ["migrations/*.sql"], "args": ["--only", "{file}"]},
        "team.owner": "payments",          # any other key: opaque to heph, kept for your own tools
    },
)
"#,
    );
    ws.write_file("db/migrations/001_init.sql", "create table t (id int);\n");
    let engine = ws.reopen()?;
    let root = ws.dir.path();

    let file_row = |addr: &str, action: &str, label: &str, command: &[&str], text: &str| {
        json!({
            "addr": addr,
            "action": action,
            "label": label,
            "scope": "file",
            "source": "disk",
            "command": command,
            "port_slots": [],
            "command_text": text,
            "env": {},
            "debug": null,
            "truncated": false,
            "symbols": [],
        })
    };

    // Example 2.
    let ide = "//web/checkout:test_ide";
    let env = "NODE_OPTIONS=--inspect-brk=127.0.0.1:{port}";
    let debug_sym = |name: &str, line: u32, quoted: &str| {
        json!({
            "name": name,
            "line": line,
            "label": "debug",
            "command": ["heph", "run", "--env", env, ide, "--", "src/cart.test.ts", "-t", name, "--no-file-parallelism"],
            "port_slots": [3],
            "command_text": format!("heph run --env '{env}' {ide} -- src/cart.test.ts -t {quoted} --no-file-parallelism"),
        })
    };
    let run_sym = |name: &str, line: u32, quoted: &str| {
        json!({
            "name": name,
            "line": line,
            "label": "run",
            "command": ["heph", "run", "--force", ide, "--", "src/cart.test.ts", "-t", name],
            "port_slots": [],
            "command_text": format!("heph run --force {ide} -- src/cart.test.ts -t {quoted}"),
        })
    };
    let a = inspect(&engine, root, "web/checkout/src/cart.test.ts").await?;
    assert_eq!(
        serde_json::to_value(&a)?,
        json!({
            "rows": [
                file_row(
                    "//web/checkout:test",
                    "test",
                    "vitest (cached)",
                    &["heph", "run", "--force", "//web/checkout:test"],
                    "heph run --force //web/checkout:test",
                ),
                {
                    "addr": ide,
                    "action": "debug",
                    "label": "debug",
                    "scope": "both",
                    "source": "disk",
                    "command": ["heph", "run", "--env", env, ide, "--", "src/cart.test.ts", "--no-file-parallelism"],
                    "port_slots": [3],
                    "command_text": format!("heph run --env '{env}' {ide} -- src/cart.test.ts --no-file-parallelism"),
                    "env": {"NODE_OPTIONS": "--inspect-brk=127.0.0.1:{port}"},
                    "debug": {"protocol": "v8-inspector", "transport": "tcp", "path_map": []},
                    "truncated": false,
                    "symbols": [
                        debug_sym("cart", 2, "cart"),
                        debug_sym("adds an item", 3, "'adds an item'"),
                        debug_sym("charges %i", 4, "'charges %i'"),
                    ],
                },
                {
                    "addr": ide,
                    "action": "test",
                    "label": "test",
                    "scope": "symbols",
                    "source": "disk",
                    "command": ["heph", "run", "--force", ide],
                    "port_slots": [],
                    "command_text": format!("heph run --force {ide}"),
                    "env": {},
                    "debug": null,
                    "truncated": false,
                    "symbols": [
                        run_sym("cart", 2, "cart"),
                        run_sym("adds an item", 3, "'adds an item'"),
                        run_sym("charges %i", 4, "'charges %i'"),
                    ],
                },
            ],
            "skipped": [],
        })
    );

    // Example 3.
    let ide = "//payments/py:pytest_ide";
    let debugpy = [
        "-m",
        "debugpy",
        "--listen",
        "127.0.0.1:{port}",
        "--wait-for-client",
        "-m",
        "pytest",
    ];
    let debugpy_text = "-m debugpy --listen '127.0.0.1:{port}' --wait-for-client -m pytest";
    let py_debug_sym = |name: &str, line: u32| {
        let target = format!("tests/test_charge.py::{name}");
        let mut command = vec!["heph", "run", ide, "--"];
        command.extend(debugpy);
        command.push(&target);
        json!({
            "name": name,
            "line": line,
            "label": "debug",
            "command": command,
            "port_slots": [7],
            "command_text": format!("heph run {ide} -- {debugpy_text} {target}"),
        })
    };
    let py_test_sym = |name: &str, line: u32| {
        let target = format!("tests/test_charge.py::{name}");
        json!({
            "name": name,
            "line": line,
            "label": "test",
            "command": ["heph", "run", "--force", ide, "--", "-m", "pytest", target],
            "port_slots": [],
            "command_text": format!("heph run --force {ide} -- -m pytest {target}"),
        })
    };
    let mut debug_command = vec!["heph", "run", ide, "--"];
    debug_command.extend(debugpy);
    debug_command.push("tests/test_charge.py");
    let a = inspect(&engine, root, "payments/py/tests/test_charge.py").await?;
    assert_eq!(
        serde_json::to_value(&a)?,
        json!({
            "rows": [
                file_row(
                    "//payments/py:pytest",
                    "test",
                    "pytest (cached)",
                    &["heph", "run", "--force", "//payments/py:pytest"],
                    "heph run --force //payments/py:pytest",
                ),
                {
                    "addr": ide,
                    "action": "debug",
                    "label": "debug",
                    "scope": "both",
                    "source": "disk",
                    "command": debug_command,
                    "port_slots": [7],
                    "command_text": format!("heph run {ide} -- {debugpy_text} tests/test_charge.py"),
                    "env": {},
                    "debug": {"protocol": "debugpy", "transport": "tcp", "path_map": []},
                    "truncated": false,
                    "symbols": [py_debug_sym("test_charge", 2), py_debug_sym("test_refund", 9)],
                },
                {
                    "addr": ide,
                    "action": "test",
                    "label": "test",
                    "scope": "symbols",
                    "source": "disk",
                    "command": ["heph", "run", "--force", ide],
                    "port_slots": [],
                    "command_text": format!("heph run --force {ide}"),
                    "env": {},
                    "debug": null,
                    "truncated": false,
                    "symbols": [py_test_sym("test_charge", 2), py_test_sym("test_refund", 9)],
                },
            ],
            "skipped": [],
        })
    );

    // Example 4.
    let a = inspect(&engine, root, "cmd/server/main.go").await?;
    assert_eq!(
        serde_json::to_value(&a)?,
        json!({
            "rows": [file_row(
                "//cmd/server:dev",
                "run",
                "run server",
                &["heph", "run", "--force", "//cmd/server:dev"],
                "heph run --force //cmd/server:dev",
            )],
            "skipped": [],
        })
    );

    // Example 5, whose opaque key is kept beside `heph.source`.
    let a = inspect(&engine, root, "db/migrations/001_init.sql").await?;
    assert_eq!(
        serde_json::to_value(&a)?,
        json!({
            "rows": [file_row(
                "//db:migrate",
                "run",
                "run",
                &["heph", "run", "--force", "//db:migrate", "--", "--only", "migrations/001_init.sql"],
                "heph run --force //db:migrate -- --only migrations/001_init.sql",
            )],
            "skipped": [],
        })
    );
    let spec = ws.get_spec("//db:migrate").await?;
    assert_eq!(
        spec.annotations.get("team.owner"),
        Some(&Value::String("payments".to_string()))
    );
    Ok(())
}
