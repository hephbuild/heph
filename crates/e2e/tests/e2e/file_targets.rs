#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `Engine::file_targets` over the real engine. It is the one resolver behind
//! `heph inspect file`, `heph/fileTargets` and codeLens. The tests cover:
//!
//! - which packages own a file;
//! - what is left of the answer after a failure;
//! - the cap on targets whose hint is unknown;
//! - that only this resolver scans files;
//! - on-disk names;
//! - that line numbers are for display only;
//! - that a family's row flags come from its bound row.

use crate::common::{Workspace, artifact_string, run_drain, run_drain_events};
use hattach::{At, Row};
use hcore::hmemoizer::downcast_chain_ref;
use heph::engine::discovery::Stage;
use heph::engine::error::{CancelledError, is_cancelled};
use heph::engine::fault_provider::{FactsFn, FaultProvider, Faults};
use heph::engine::{Engine, ExplainReason, FileTargets, FileTargetsRefused, Skipped};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::{ListedFacts, Matcher};
use hplugin::provider::{AttachDecl, MetaDecl, TargetMeta};
use std::sync::Arc;

/// `file_targets` of `file` on a fresh request, with `--explain`.
async fn resolve(
    e: &Arc<Engine>,
    file: &str,
    text: Option<&str>,
    line: Option<u32>,
) -> anyhow::Result<FileTargets> {
    Arc::clone(e)
        .file_targets(
            e.new_state(),
            file,
            text.map(|t| Arc::<[u8]>::from(t.as_bytes())),
            line,
            true,
        )
        .await
}

fn addrs(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|r| r.addr.format()).collect()
}

fn row<'r>(ft: &'r FileTargets, addr: &str) -> &'r Row {
    ft.rows
        .iter()
        .find(|r| r.addr.format() == addr)
        .unwrap_or_else(|| panic!("no row {addr} in {:?}", addrs(&ft.rows)))
}

fn reason(ft: &FileTargets, addr: &str) -> Option<ExplainReason> {
    ft.explain
        .as_ref()?
        .targets
        .iter()
        .find(|t| t.addr.format() == addr)
        .map(|t| t.reason)
}

fn static_target(addr: &str) -> heph::pluginstatictarget::Target {
    heph::pluginstatictarget::Target {
        addr: addr.to_owned(),
        driver: "bash".to_owned(),
        run: Some("echo x > $OUT".to_owned()),
        ..Default::default()
    }
}

/// A meta attaching `files`, as a provider's `get` answers it.
fn attaching(files: &str) -> anyhow::Result<Arc<TargetMeta>> {
    let meta = TargetMeta::check(&MetaDecl {
        attach: vec![AttachDecl::file(files)],
        ..MetaDecl::default()
    })?
    .meta
    .expect("declares attach");
    Ok(Arc::new(meta))
}

/// A listing whose hint is `hint` for the targets in `hinted`, and the
/// static provider's empty hint for the rest.
fn hints(hinted: Vec<(Addr, Vec<&'static str>)>) -> FactsFn {
    FactsFn::new(move |addr, _| {
        let hint = hinted
            .iter()
            .find(|(a, _)| a == addr)
            .map(|(_, h)| h.clone())
            .unwrap_or_default();
        Some(
            ListedFacts::default()
                .with_attach_hint(hint)
                .with_family(false),
        )
    })
}

fn fault_workspace(provider: FaultProvider) -> anyhow::Result<htestkit::Workspace> {
    htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()
}

/// Whether `err` is a cancel by the engine's one rule (`is_cancelled`): a
/// `CancelledError` on the chain, or an aggregate whose members are all one. A
/// provider with two dependencies in flight gives such an aggregate.
fn cancelled(err: &anyhow::Error) -> bool {
    is_cancelled(err)
}

const PAT: &str = r"^func (Test\w+)";

/// A file sees the targets of its own package and of every ancestor, never
/// those of a sibling. A listed `attach_hint` that does not cover the file is
/// trusted: the target is neither attached nor fetched, whatever its meta says.
#[tokio::test]
async fn file_targets_owners() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let t = |name: &str, attach: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", run = "echo x > $OUT", out = "o", attach = ["{attach}"])"#
        )
    };
    ws.write_build_file("", &t("root", "p/q/*.go"));
    ws.write_build_file("p", &t("mid", "q/*.go"));
    ws.write_build_file("p/q", &t("own", "*.go"));
    // A sibling of `p/q` whose glob would match the same relative name.
    ws.write_build_file("p/r", &t("sib", "*.go"));
    ws.write_build_file("p/q/s", &t("child", "*.go"));
    ws.write_file("p/q/f.go", "package q\n");
    ws.write_file("p/r/f.go", "package r\n");
    ws.write_file("p/q/s/f.go", "package s\n");

    let ft = resolve(&ws.engine, "p/q/f.go", None, None).await?;
    assert_eq!(ft.file, "p/q/f.go");
    assert_eq!(addrs(&ft.rows), ["//:root", "//p:mid", "//p/q:own"]);
    assert!(ft.rows.iter().all(|r| matches!(r.at, At::File)));
    assert!(ft.skipped.is_empty(), "{:?}", ft.skipped);
    let explain = ft.explain.as_ref().expect("explain");
    assert_eq!(
        explain
            .owners
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        ["p/q", "p", ""]
    );
    // Neither the sibling nor the child package is consulted.
    for addr in ["//p/r:sib", "//p/q/s:child"] {
        assert_eq!(reason(&ft, addr), None, "{addr}");
    }
    assert_eq!(ft.with_entries, 3);

    // A listed hint that says "not this file" is trusted. There is no row and
    // no `get`, although `get` would return a meta that attaches the file.
    let liar = parse_addr("//p/q:liar")?;
    let honest = parse_addr("//p/q:honest")?;
    let provider = FaultProvider::new(
        vec![static_target("//p/q:liar"), static_target("//p/q:honest")],
        Faults {
            meta: vec![
                (liar.clone(), attaching("f.go")?),
                (honest.clone(), attaching("f.go")?),
            ],
            listed_facts: Some(hints(vec![
                (liar.clone(), vec!["nope.go"]),
                (honest.clone(), vec!["f.go"]),
            ])),
            ..Faults::default()
        },
    )?;
    let gets = provider.gets();
    let fws = fault_workspace(provider)?;
    fws.write_file("p/q/f.go", "package q\n");
    let ft = resolve(&fws.engine, "p/q/f.go", None, None).await?;
    assert_eq!(addrs(&ft.rows), ["//p/q:honest"]);
    assert_eq!(reason(&ft, "//p/q:liar"), Some(ExplainReason::GlobNoMatch));
    let fetched = gets.addrs();
    assert!(fetched.contains(&honest), "{fetched:?}");
    assert!(!fetched.contains(&liar), "{fetched:?}");
    Ok(())
}

/// A listed target that turns out not to exist is not a skip, but `--explain`
/// says `not_found`. Either its own `get` says so, or, for a family, the `get`
/// of its first row. In the first case the target does not count among the
/// targets with entries, although its listed hint did. A family still counts.
#[tokio::test]
async fn not_found_is_explained() -> anyhow::Result<()> {
    let ok = parse_addr("//p:ok")?;
    let gone = parse_addr("//p:gone")?;
    let fam = parse_addr("//p:fam")?;
    let family_meta = TargetMeta::check(&MetaDecl {
        params: vec![("test".to_owned(), None)],
        attach: vec![AttachDecl {
            files: vec!["*_test.go".to_owned()],
            line: None,
            pattern: Some(PAT.to_owned()),
            bind: [("test".to_owned(), "{symbol}".to_owned())].into(),
        }],
        ..MetaDecl::default()
    })?
    .meta
    .expect("declares attach");
    let provider = FaultProvider::new(
        vec![static_target("//p:ok"), static_target("//p:fam")],
        Faults {
            meta: vec![
                (ok.clone(), attaching("a_test.go")?),
                (fam.clone(), Arc::new(family_meta)),
            ],
            vanished: vec![(gone.clone(), Vec::new())],
            listed_facts: Some(hints(vec![
                (ok.clone(), vec!["a_test.go"]),
                (gone.clone(), vec!["a_test.go"]),
                (fam.clone(), vec!["*_test.go"]),
            ])),
            ..Faults::default()
        },
    )?;
    let ws = fault_workspace(provider)?;
    ws.write_file("p/a_test.go", "package p\n\nfunc TestA(t *testing.T) {}\n");

    let ft = resolve(&ws.engine, "p/a_test.go", None, None).await?;
    assert_eq!(addrs(&ft.rows), ["//p:ok"]);
    assert!(ft.skipped.is_empty(), "{:?}", ft.skipped);
    assert_eq!(reason(&ft, "//p:gone"), Some(ExplainReason::NotFound));
    // The static provider has no `//p:fam@test=TestA`: the probe of the
    // family's first row answers that it does not exist.
    assert_eq!(reason(&ft, "//p:fam"), Some(ExplainReason::NotFound));
    // `ok` and `fam`. `gone` does not count once its `get` says it is missing.
    assert_eq!(ft.with_entries, 2);
    Ok(())
}

/// When the `list` of an ancestor or the `get` of a candidate fails, the rest
/// of the answer stays, with a skip that names what is missing. A cancelled
/// request fails the call with `Cancelled`, whether the cancel came before or
/// during the call.
#[tokio::test]
async fn file_targets_partial_on_failure() -> anyhow::Result<()> {
    let ok = parse_addr("//p:ok")?;
    let broken = parse_addr("//p:broken")?;
    let faults = || -> anyhow::Result<Faults> {
        Ok(Faults {
            meta: vec![
                (ok.clone(), attaching("f.go")?),
                (broken.clone(), attaching("f.go")?),
            ],
            listed_facts: Some(hints(vec![
                (ok.clone(), vec!["f.go"]),
                (broken.clone(), vec!["f.go"]),
            ])),
            ..Faults::default()
        })
    };
    let targets = || vec![static_target("//p:ok"), static_target("//p:broken")];

    let provider = FaultProvider::new(
        targets(),
        Faults {
            fail_list: vec![String::new()],
            fail_get: vec![broken.clone()],
            ..faults()?
        },
    )?;
    let ws = fault_workspace(provider)?;
    ws.write_file("p/f.go", "package p\n");
    let ft = resolve(&ws.engine, "p/f.go", None, None).await?;
    assert_eq!(addrs(&ft.rows), ["//p:ok"]);
    let codes: Vec<&str> = ft.skipped.iter().map(Skipped::code).collect();
    assert_eq!(codes.len(), 2, "{:?}", ft.skipped);
    assert!(
        ft.skipped.iter().any(
            |s| matches!(s, Skipped::ListFailed { package, provider, .. }
                if package.as_str().is_empty() && provider == "faulty")
        ),
        "{:?}",
        ft.skipped
    );
    assert!(
        ft.skipped
            .iter()
            .any(|s| matches!(s, Skipped::GetFailed { addr, .. } if *addr == broken)),
        "{:?}",
        ft.skipped
    );
    assert_eq!(reason(&ft, "//p:broken"), Some(ExplainReason::GetFailed));

    // Cancelled before the call.
    let rs = ws.engine.new_state();
    rs.ctoken().cancel();
    let err = Arc::clone(&ws.engine)
        .file_targets(rs, "p/f.go", None, None, false)
        .await
        .expect_err("cancelled");
    assert!(
        downcast_chain_ref::<CancelledError>(&err).is_some(),
        "{err:#}"
    );

    // Cancelled while the owner's `list` is in flight.
    let started = Arc::new(tokio::sync::Notify::new());
    let provider = FaultProvider::new(
        targets(),
        Faults {
            cancel_at: Some((Stage::List, "p".to_owned(), Arc::clone(&started))),
            ..faults()?
        },
    )?;
    let ws = fault_workspace(provider)?;
    ws.write_file("p/f.go", "package p\n");
    let rs = ws.engine.new_state();
    let call = Arc::clone(&ws.engine).file_targets(Arc::clone(&rs), "p/f.go", None, None, false);
    let cancel = async {
        started.notified().await;
        rs.ctoken().cancel();
    };
    let (res, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(call, cancel)
    })
    .await?;
    let err = res.expect_err("cancelled");
    assert!(cancelled(&err), "{err:#}");
    Ok(())
}

/// 300 targets whose listing gives no hint: the first 256 are fetched to
/// learn their entries, and the other 44 are skipped as `facts_unknown_cap`.
#[tokio::test]
async fn facts_unknown_cap() -> anyhow::Result<()> {
    let targets = (0..300)
        .map(|i| static_target(&format!("//p:t{i:03}")))
        .collect();
    let provider = FaultProvider::new(
        targets,
        Faults {
            facts_unknown: true,
            ..Faults::default()
        },
    )?;
    let gets = provider.gets();
    let ws = fault_workspace(provider)?;
    ws.write_file("p/f.go", "package p\n");
    let ft = resolve(&ws.engine, "p/f.go", None, None).await?;
    assert!(ft.rows.is_empty());
    assert_eq!(
        gets.addrs().len(),
        heph::engine::file_targets::MAX_UNKNOWN_GETS
    );
    assert_eq!(gets.addrs().len(), 256);
    let capped: Vec<&Skipped> = ft
        .skipped
        .iter()
        .filter(|s| matches!(s, Skipped::FactsUnknownCap { cap: 256, .. }))
        .collect();
    assert_eq!(capped.len(), 44);
    assert_eq!(ft.skipped.len(), 44, "{:?}", ft.skipped);
    let explain = ft.explain.as_ref().expect("explain");
    let count = |r: ExplainReason| explain.targets.iter().filter(|t| t.reason == r).count();
    assert_eq!(count(ExplainReason::FactsUnknownCap), 44);
    assert_eq!(count(ExplainReason::NoAttachEntries), 256);
    Ok(())
}

/// A file on disk over the scan limit is never read. Its size comes from its
/// metadata, it is skipped as `file_too_large` with that size, and its file
/// rows still appear. The file is sparse (4 GiB, no blocks) and unreadable, so
/// the call would fail if the resolver opened it.
#[tokio::test]
async fn file_too_large_on_disk_is_not_read() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "t_run", driver = "bash", run = "echo ${{param:test}} > $OUT", out = "r",
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])
target(name = "suite", driver = "bash", run = "echo s > $OUT", out = "s", attach = ["*_test.go"])
"#
        ),
    );
    ws.write_file("p/big_test.go", "");
    let path = ws.dir.path().join("p/big_test.go");
    let size: u64 = 4 << 30;
    assert!(size > u64::try_from(hattach::MAX_SCAN_BYTES)?);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_len(size)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;

    let res = resolve(&ws.engine, "p/big_test.go", None, None).await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    let ft = res?;
    assert_eq!(addrs(&ft.rows), ["//p:suite"]);
    assert!(
        matches!(
            ft.skipped.as_slice(),
            [Skipped::Scan { addr: None, skip: hattach::ScanSkip::FileTooLarge { size: s } }] if *s == size
        ),
        "{:?}",
        ft.skipped
    );
    Ok(())
}

/// The scan caps the matches of each pattern, not their sum over the targets
/// that share them: two targets over 6,000 matches would be 12,000 rows. The
/// call builds the first `MAX_ROWS` rows and reports the rest as one
/// `rows_truncated` skip. `--explain` still counts every row of each target.
#[tokio::test]
async fn rows_truncated_over_every_target() -> anyhow::Result<()> {
    const MATCHES: usize = 6_000;
    const { assert!(MATCHES <= hattach::MAX_MATCHES && 2 * MATCHES > heph::engine::MAX_ROWS) };
    let ws = Workspace::new();
    let target = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", run = "echo ${{param:test}} > $OUT", out = "r",
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])
"#
        )
    };
    ws.write_build_file("p", &format!("{}{}", target("a"), target("b")));
    let text: String = (0..MATCHES)
        .map(|i| format!("func Test{i}(t *testing.T) {{}}\n"))
        .collect();
    ws.write_file("p/a_test.go", &text);

    let ft = resolve(&ws.engine, "p/a_test.go", None, None).await?;
    assert_eq!(ft.rows.len(), heph::engine::MAX_ROWS);
    assert!(
        matches!(
            ft.skipped.as_slice(),
            [Skipped::RowsTruncated { kept }] if *kept == heph::engine::MAX_ROWS
        ),
        "{:?}",
        ft.skipped
    );
    for addr in ["//p:a", "//p:b"] {
        assert_eq!(
            reason(&ft, addr),
            Some(ExplainReason::Attached { rows: MATCHES }),
            "{addr}"
        );
    }
    Ok(())
}

/// BUILD evaluation, a query over `//...` and a run over `//...` never scan a
/// file for `attach`. `file_targets` on a file with a pattern entry does.
#[tokio::test]
async fn no_scan_outside_file_targets() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "suite", driver = "bash", run = "echo s > $OUT", out = "s", attach = ["*_test.go"])
target(name = "t_run", driver = "bash", run = "echo ${{param:test}} > $OUT", out = "r",
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])
"#
        ),
    );
    ws.write_file("p/a_test.go", "package p\n\nfunc TestA(t *testing.T) {}\n");
    let e = &ws.engine;
    let all = Matcher::PackagePrefix("".into());

    {
        use futures::TryStreamExt as _;
        let found: Vec<Addr> = Arc::clone(e)
            .query(e.new_state(), &all, heph::engine::Discovery::Complete)
            .try_collect()
            .await?;
        assert!(!found.is_empty());
    }
    assert_eq!(e.scan_counters().requests(), 0, "query //...");
    let (res, _) = run_drain_events(e, &all).await;
    let batch = res?;
    assert_eq!(batch.families_skipped, 1);
    assert_eq!(e.scan_counters().requests(), 0, "run //...");

    let ft = resolve(e, "p/a_test.go", None, None).await?;
    assert_eq!(addrs(&ft.rows), ["//p:suite", "//p:t_run@test=TestA"]);
    assert!(e.scan_counters().requests() > 0);
    Ok(())
}

/// A client path that differs in case from the directory entry resolves to the
/// on-disk spelling. `{file}` binds that spelling and globs match it. The
/// answer is the same on Linux and macOS, so nothing here depends on the
/// platform.
#[tokio::test]
async fn attach_on_disk_names() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "by_glob", driver = "bash", run = "echo ${param:file} > $OUT", out = "o",
    params = {"file": heph.core.param()},
    attach = [heph.core.attach("*_test.go", bind = {"file": "{file}"})])
target(name = "lit", driver = "bash", run = "echo l > $OUT", out = "l", attach = ["foo_test.go"])
"#,
    );
    ws.write_file("p/Foo_test.go", "package p\n");

    let ft = resolve(&ws.engine, "P/foo_test.go", None, None).await?;
    assert_eq!(ft.file, "p/Foo_test.go");
    assert_eq!(addrs(&ft.rows), ["//p:by_glob@file=Foo_test.go"]);
    assert_eq!(reason(&ft, "//p:lit"), Some(ExplainReason::GlobNoMatch));

    // The on-disk spelling itself gives the same answer.
    let exact = resolve(&ws.engine, "p/Foo_test.go", None, None).await?;
    assert_eq!(exact.file, ft.file);
    assert_eq!(addrs(&exact.rows), addrs(&ft.rows));
    assert_eq!(non_utf8_names(&ft), Vec::<String>::new());
    Ok(())
}

fn non_utf8_names(ft: &FileTargets) -> Vec<String> {
    ft.explain
        .as_ref()
        .map(|e| e.non_utf8_names.clone())
        .unwrap_or_default()
}

/// Two entries differ only in case. A path with the exact spelling of one
/// resolves to it. Any other spelling is ambiguous, so the file is missing and
/// keeps the client's spelling. The behavior is the same on every OS. A
/// case-insensitive filesystem, the default on macOS, cannot hold such a pair,
/// so there the test has nothing to run.
#[tokio::test]
async fn attach_on_disk_names_case_fold_ambiguous() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "lower", driver = "bash", run = "echo l > $OUT", out = "l", attach = ["foo_test.go"])
target(name = "upper", driver = "bash", run = "echo u > $OUT", out = "u", attach = ["Foo_test.go"])
"#,
    );
    ws.write_file("p/Foo_test.go", "package p\n");
    ws.write_file("p/foo_test.go", "package p\n");
    let names: Vec<String> = std::fs::read_dir(ws.dir.path().join("p"))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.eq_ignore_ascii_case("foo_test.go"))
        .collect();
    if names.len() < 2 {
        eprintln!(
            "skipping attach_on_disk_names_case_fold_ambiguous: the filesystem folds case, so the pair cannot exist"
        );
        return Ok(());
    }

    for (spelled, want) in [
        ("p/foo_test.go", "//p:lower"),
        ("p/Foo_test.go", "//p:upper"),
    ] {
        let ft = resolve(&ws.engine, spelled, None, None).await?;
        assert_eq!(ft.file, spelled);
        assert_eq!(addrs(&ft.rows), [want], "{spelled}");
    }

    let err = resolve(&ws.engine, "p/FOO_test.go", None, None)
        .await
        .expect_err("ambiguous: missing");
    assert!(
        matches!(
            err.downcast_ref::<FileTargetsRefused>(),
            Some(FileTargetsRefused::Missing { path }) if path == "p/FOO_test.go"
        ),
        "{err:#}"
    );
    // With a buffer, the answer uses the client's spelling, which no entry
    // matches.
    let ft = resolve(&ws.engine, "p/FOO_test.go", Some("package p\n"), None).await?;
    assert_eq!(ft.file, "p/FOO_test.go");
    assert!(ft.rows.is_empty(), "{:?}", addrs(&ft.rows));
    assert_eq!(reason(&ft, "//p:lower"), Some(ExplainReason::GlobNoMatch));
    assert_eq!(reason(&ft, "//p:upper"), Some(ExplainReason::GlobNoMatch));
    Ok(())
}

/// A file name that is not UTF-8 is never matched, because no client can name
/// it. `--explain` names it, escaped. Its package does not list at all: the
/// walker refuses a directory that holds such a name, as the build does. So
/// the answer for a sibling has no rows and one `list_failed` skip for the
/// package. The behavior is the same on every OS. APFS, the default on macOS,
/// refuses such a name, so there the test has nothing to run.
#[tokio::test]
async fn attach_non_utf8_names() -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t", attach = ["*_test.go"])"#,
    );
    ws.write_file("p/a_test.go", "package p\n");
    let raw = std::ffi::OsStr::from_bytes(b"caf\xe9_test.go");
    if let Err(err) = std::fs::write(ws.dir.path().join("p").join(raw), "package p\n") {
        eprintln!(
            "skipping attach_non_utf8_names: the filesystem refuses a non-UTF-8 name ({err})"
        );
        return Ok(());
    }

    // `--explain` on a sibling names it. The package does not list, so the
    // sibling has no rows, and the skip says which package and why.
    let ft = resolve(&ws.engine, "p/a_test.go", None, None).await?;
    assert!(ft.rows.is_empty(), "{:?}", addrs(&ft.rows));
    let failed = ft
        .skipped
        .iter()
        .filter(|s| matches!(s, Skipped::ListFailed { package, .. } if package.as_str() == "p"))
        .count();
    assert_eq!(failed, 1, "{:?}", ft.skipped);
    assert_eq!(non_utf8_names(&ft), [r"p/caf\xe9_test.go"]);

    // A client's lossy spelling of it resolves to no file. With a buffer, the
    // answer uses that spelling, and `--explain` names the real entry.
    let lossy = "p/caf\u{FFFD}_test.go";
    let err = resolve(&ws.engine, lossy, None, None)
        .await
        .expect_err("missing");
    assert!(
        matches!(
            err.downcast_ref::<FileTargetsRefused>(),
            Some(FileTargetsRefused::Missing { .. })
        ),
        "{err:#}"
    );
    let ft = resolve(&ws.engine, lossy, Some("package p\n"), None).await?;
    assert_eq!(ft.file, lossy);
    assert_eq!(non_utf8_names(&ft), [r"p/caf\xe9_test.go"]);

    // Without --explain, nothing is collected.
    let ft = Arc::clone(&ws.engine)
        .file_targets(ws.engine.new_state(), "p/a_test.go", None, None, false)
        .await?;
    assert!(ft.explain.is_none());
    Ok(())
}

/// Line numbers are for display only. An address taken from one version of the
/// text still runs its own symbol after lines are inserted above it, even
/// though its old line then holds another row.
#[tokio::test]
async fn ranges_stale_lens_runs_its_address() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "t_run", driver = "bash", run = "echo ${{param:test}} > $OUT", out = "r",
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])
"#
        ),
    );
    let v1 = "package p\n\nfunc TestA(t *testing.T) {}\n\nfunc TestB(t *testing.T) {}\n";
    ws.write_file("p/a_test.go", v1);
    let e = &ws.engine;

    let ft = resolve(e, "p/a_test.go", None, Some(5)).await?;
    assert_eq!(addrs(&ft.rows), ["//p:t_run@test=TestB"]);
    let lens = ft.rows.first().expect("TestB's row");
    assert!(matches!(&lens.at, At::Symbol { line: 5, symbol, .. } if &**symbol == "TestB"));
    let stale = lens.addr.format();

    // An unsaved edit inserts two lines: line 5 now holds TestA.
    let v2 = format!("// one\n// two\n{v1}");
    let ft = resolve(e, "p/a_test.go", Some(&v2), Some(5)).await?;
    assert_eq!(addrs(&ft.rows), ["//p:t_run@test=TestA"]);
    let ft = resolve(e, "p/a_test.go", Some(&v2), Some(7)).await?;
    assert_eq!(addrs(&ft.rows), [stale.as_str()]);

    // The stale lens's address still runs TestB.
    assert_eq!(run_drain(e, &stale).await, "TestB\n");
    Ok(())
}

/// A family has no def of its own, but its rows appear, with `entrypoint`,
/// `cached` and `--force` read from the def of the bound row. A target that
/// is not an entrypoint but turns caching off is not `cached` and gets no
/// `--force`.
#[tokio::test]
async fn def_walks_skip_families_file_targets() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let family = |name: &str, extra: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", run = "echo ${{param:test}} > $OUT", out = "o", {extra}
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])"#
        )
    };
    let build = [
        format!(
            r#"target(name = "ep_run", driver = "bash", run = "echo ${{param:test}}", entrypoint = True,
    params = {{"test": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])"#
        ),
        family("c_run", ""),
        family("nc_run", "cache = False,"),
        r#"target(name = "suite", driver = "bash", run = "echo s > $OUT", out = "s", attach = ["*_test.go"])"#.to_owned(),
        r#"target(name = "suite_nc", driver = "bash", run = "echo s > $OUT", out = "s", cache = False, attach = ["*_test.go"])"#.to_owned(),
    ]
    .join("\n");
    ws.write_build_file("p", &build);
    ws.write_file("p/a_test.go", "package p\n\nfunc TestA(t *testing.T) {}\n");

    let ft = resolve(&ws.engine, "p/a_test.go", None, None).await?;
    assert!(ft.skipped.is_empty(), "{:?}", ft.skipped);
    let force = |r: &Row| r.argv.iter().any(|a| a == "--force");
    for (addr, entrypoint, cached) in [
        ("//p:ep_run@test=TestA", true, false),
        ("//p:c_run@test=TestA", false, true),
        ("//p:nc_run@test=TestA", false, false),
        ("//p:suite", false, true),
        ("//p:suite_nc", false, false),
    ] {
        let r = row(&ft, addr);
        assert_eq!(
            (r.entrypoint, r.cached, force(r)),
            (entrypoint, cached, cached),
            "{addr}: {:?}",
            r.argv
        );
        assert_eq!(r.argv.last().map(String::as_str), Some(addr));
        assert_eq!(r.argv.get(1).map(String::as_str), Some("run"));
    }
    // The family's own address never resolves a def. A run of the row's
    // address builds the bound value.
    assert_eq!(
        artifact_string(&*ws.run("//p:c_run@test=TestA").await?),
        "TestA\n"
    );
    Ok(())
}

/// The editor and the CLI answer the same document for the same bytes.
/// `file_targets` of `EngineLsp`, here over an unsaved buffer, is what
/// `heph/fileTargets` returns and what codeLens renders. It must equal the
/// resolver's answer for those bytes as `heph inspect file --json` renders it
/// (`FileView`). The `heph.run` argument of each lens is a row of that
/// document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lsp_codelens_matches_inspect() -> anyhow::Result<()> {
    use heph::engine::{EngineLsp, FileView};
    use hplugin::lsp::{FileTargetsQuery, LspEngine as _, row_json};

    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "t_run", driver = "bash", entrypoint = True,
    run = "echo ${{param:test}} ${{endpoint:debug}}",
    doc = "Run test\n\nOne test function, uncached.",
    params = {{"test": heph.core.param()}},
    endpoints ={{"debug": heph.core.endpoint(protocol = "delve", port = 2345)}},
    attach = [heph.core.attach("*_test.go", pattern = r"{PAT}", bind = {{"test": "{{symbol}}"}})])
target(name = "suite", driver = "bash", run = "echo s > $OUT", out = "s", attach = ["*_test.go"])
target(name = "bad", driver = "bash", run = "echo ${{param:flag}} > $OUT", out = "b",
    params = {{"flag": heph.core.param()}},
    attach = [heph.core.attach("*_test.go", pattern = r"^// (\S+)", bind = {{"flag": "{{symbol}}"}})])
"#
        ),
    );
    ws.write_file(
        "p/a_test.go",
        "package p\n\nfunc TestOnDisk(t *testing.T) {}\n",
    );
    // The buffer, not the file on disk: only its tests may show.
    // `-v` binds a value the param rules refuse: a `value_unaddressable` skip.
    let buffer = "// -v\npackage p\n\nfunc TestA(t *testing.T) {}\n\nfunc TestB(t *testing.T) {}\n";

    let cli = resolve(&ws.engine, "p/a_test.go", Some(buffer), None).await?;
    let cli = serde_json::to_value(FileView::from(&cli))?;

    let lsp = EngineLsp::new(Arc::clone(&ws.engine));
    let answer = tokio::task::spawn_blocking(move || {
        lsp.file_targets(FileTargetsQuery {
            file: "p/a_test.go".to_owned(),
            text: Some(Arc::from(buffer.as_bytes())),
            line: None,
            explain: true,
        })
    })
    .await?
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    assert_eq!(answer.json, cli);
    let rows: Vec<String> = cli["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["addr"].as_str().expect("addr").to_owned())
        .collect();
    assert_eq!(
        rows,
        ["//p:suite", "//p:t_run@test=TestA", "//p:t_run@test=TestB"],
        "{cli:#}"
    );
    // A row lists its endpoints, sorted by name, and has no `debug` key.
    assert_eq!(
        cli["rows"][1]["endpoints"],
        serde_json::json!([{"name": "debug", "protocol": "delve", "port": 2345}]),
        "{cli:#}"
    );
    assert!(cli["rows"][1].get("debug").is_none(), "{cli:#}");
    assert_eq!(
        cli["skipped"][0]["reason"], "value_unaddressable",
        "{cli:#}"
    );
    assert_eq!(cli["skipped"][0]["addr"], "//p:bad", "{cli:#}");
    assert_eq!(cli["skipped"][0]["line"], 1, "{cli:#}");
    assert!(cli["explain"].is_object(), "{cli:#}");
    // A lens's argument is the document's row, byte for byte.
    assert_eq!(answer.rows.len(), rows.len());
    for (i, row) in answer.rows.iter().enumerate() {
        assert_eq!(row_json(row)?, cli["rows"][i], "row {i}");
    }
    Ok(())
}
