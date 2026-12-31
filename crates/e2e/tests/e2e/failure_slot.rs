//! The last-failure slot (`<home>/failures/<addr-key>/`): filled once per failed
//! run, read by the failure box, cleared when the target next resolves, and
//! never part of the cache. Every test has its own `TempDir` home.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use hcore::failure::LogRef;
use hcore::failure_log::{TailRead, open_tail};
use heph::engine::error::TargetFailure;
use heph::engine::failure_slot::SlotFor;
use heph::engine::{Config, Engine, OutputMatcher, RemoteCacheDef, ResultOptions};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Resolve `addr` on `engine` and return the failures it recorded.
pub(crate) async fn failures(
    engine: &Arc<Engine>,
    addr: &str,
    opts: &ResultOptions,
) -> anyhow::Result<Vec<Arc<TargetFailure>>> {
    let rs = engine.new_state();
    let res = engine
        .clone()
        .result_addr(rs.clone(), &parse_addr(addr)?, OutputMatcher::All, opts)
        .await;
    assert!(res.is_err(), "{addr} must fail");
    Ok(rs.take_failures())
}

fn slot_log(engine: &Engine, addr: &str) -> Option<String> {
    let addr = parse_addr(addr).expect("addr");
    let slots = engine.failure_slots();
    slots.read(&addr)?;
    std::fs::read_to_string(slots.slot_dir(&addr).join("log.txt")).ok()
}

pub(crate) fn slot_exists(engine: &Engine, addr: &str) -> bool {
    engine
        .failure_slots()
        .slot_dir(&parse_addr(addr).expect("addr"))
        .exists()
}

/// `//pkg:name`'s build sandbox.
pub(crate) fn sandbox_dir(engine: &Engine, pkg: &str, name: &str) -> PathBuf {
    engine
        .home
        .join("sandbox")
        .join(pkg)
        .join(format!("__target_{name}"))
}

/// Wait, for a limited time, until the reclaim lane removes `dir`.
pub(crate) async fn removed(dir: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while dir.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the failed sandbox was never removed: {}",
            dir.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

pub(crate) fn render(f: &[Arc<TargetFailure>]) -> String {
    heph::commands::errors::render_failures_to_string(f, false)
}

/// Every file under `dir` whose bytes contain `needle`.
pub(crate) fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_containing(&p, needle));
        } else if std::fs::read(&p)
            .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
    out
}

#[tokio::test]
async fn failure_box_shows_exec_log_from_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo box-marker-line; exit 3")"#,
    );
    let f = failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    let out = render(&f);
    assert!(out.contains("│ box-marker-line"), "{out}");
    let path = ws
        .engine
        .failure_slots()
        .slot_dir(&parse_addr("//p:t")?)
        .join("log.txt");
    assert!(
        out.contains(&format!("full log: {}", path.display())),
        "{out}"
    );
    assert!(path.is_absolute());
    assert_eq!(
        slot_log(&ws.engine, "//p:t").as_deref(),
        Some("box-marker-line\n")
    );
    Ok(())
}

/// By default, a failed target's sandbox is removed once the failure arm has
/// read it. Its log is in the slot, and the recorded failure still has the
/// tail. The box does not mention the sandbox, because removal is the default.
#[tokio::test]
async fn a_failed_targets_sandbox_is_removed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo removed-marker; exit 3")"#,
    );
    let f = failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    removed(&sandbox_dir(&ws.engine, "p", "t")).await;
    assert_eq!(
        slot_log(&ws.engine, "//p:t").as_deref(),
        Some("removed-marker\n")
    );
    let [failure] = f.as_slice() else {
        panic!("one failure, got {}", f.len());
    };
    let tail = crate::common::failure_tail(failure).expect("the recorded tail");
    assert_eq!(tail.text, "removed-marker");
    let out = render(&f);
    assert!(out.contains("│ removed-marker"), "{out}");
    // The box does not state the default.
    assert!(!out.contains("sandbox:"), "{out}");
    Ok(())
}

/// With `--keep-failed-sandboxes`, the failed sandbox stays and the box says
/// where it is.
#[tokio::test]
async fn keep_failed_sandboxes_keeps_a_failed_targets_sandbox() -> anyhow::Result<()> {
    let ws = Workspace::keeping_failed_sandboxes();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo kept-marker; exit 3")"#,
    );
    let f = failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    let sandbox = sandbox_dir(&ws.engine, "p", "t");
    // The log is the engine's run log, kept in the slot, not in the sandbox.
    assert!(
        sandbox.is_dir(),
        "the failed run's sandbox is kept: {}",
        sandbox.display()
    );
    assert_eq!(
        slot_log(&ws.engine, "//p:t").as_deref(),
        Some("kept-marker\n")
    );
    let out = render(&f);
    assert!(out.contains("│ kept-marker"), "{out}");
    assert!(
        out.contains(&format!("  sandbox: {} (kept)\n", sandbox.display())),
        "{out}"
    );
    Ok(())
}

/// A plain driver, such as `template`, runs in process and has no sandbox. A
/// failure of its run does not mention one, with or without the flag.
#[tokio::test]
async fn a_failed_run_without_a_sandbox_names_none() -> anyhow::Result<()> {
    for ws in [Workspace::new(), Workspace::keeping_failed_sandboxes()] {
        // Not UTF-8: the template driver's run fails reading it.
        std::fs::create_dir_all(ws.dir.path().join("p"))?;
        std::fs::write(ws.dir.path().join("p/conf.j2"), b"\xff\xfe")?;
        ws.write_build_file(
            "p",
            r#"target(name = "conf", driver = "template", src = file("conf.j2"), out = "conf")"#,
        );
        let f = failures(&ws.engine, "//p:conf", &ResultOptions::default()).await?;
        let out = render(&f);
        assert!(out.contains("not valid UTF-8"), "the run failed: {out}");
        assert!(!out.contains("sandbox:"), "{out}");
    }
    Ok(())
}

#[tokio::test]
async fn failure_slot_filled_once_for_two_requesters() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "a", driver = "bash", run = "echo once; exit 1")
target(name = "grp", driver = "group", deps = ["//p:a"])
"#,
    );
    let rs = ws.engine.new_state();
    let (a, grp) = (parse_addr("//p:a")?, parse_addr("//p:grp")?);
    let opts = ResultOptions::default();
    let (ra, rg) = tokio::join!(
        ws.engine
            .clone()
            .result_addr(rs.clone(), &a, OutputMatcher::All, &opts),
        ws.engine
            .clone()
            .result_addr(rs.clone(), &grp, OutputMatcher::All, &opts),
    );
    assert!(ra.is_err() && rg.is_err());
    // The claim adds its diagnostic to the one fill. That write does not count
    // as a fill.
    ws.engine.failure_slots().writes_drained().await;
    assert!(
        hcore::failure_log::read_diagnostic(&ws.engine.failure_slots().slot_dir(&a)).is_some(),
        "the claim wrote its diagnostic"
    );
    assert_eq!(ws.engine.failure_slots().fills(), 1);
    let f = rs.take_failures();
    assert!(render(&f).contains("│ once"), "{}", render(&f));
    Ok(())
}

fn engine_with_remote(root: &Path, remote_uri: &str) -> Arc<Engine> {
    let mut e = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".to_string(),
            uri: remote_uri.to_string(),
            read: true,
            write: true,
            concurrency: 10,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root)
    })
    .expect("engine");
    e.register_provider(|init| {
        Box::new(pluginbuildfile::Provider::new(
            init.root.to_path_buf(),
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })
    .expect("provider");
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .expect("bash");
    Arc::new(e)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_target_log_not_in_cache() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let remote = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join("p"))?;
    std::fs::write(
        root.path().join("p/BUILD"),
        r#"
target(name = "ok", driver = "bash", run = "echo fine > $OUT", out = "o.txt")
target(name = "t", driver = "bash", deps = ["//p:ok"], run = "echo never-cached-marker; exit 1")
"#,
    )?;
    let engine = engine_with_remote(root.path(), &format!("file://{}", remote.path().display()));
    let rs = engine.new_state();
    let res = engine
        .clone()
        .result_addr(
            rs.clone(),
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err());
    let bg = rs.bg_pending();
    drop(rs);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while bg.load(std::sync::atomic::Ordering::Acquire) > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "uploads never drained"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(slot_log(&engine, "//p:t").is_some(), "the slot holds it");
    let home = engine.home.to_path_buf();
    assert_eq!(
        files_containing(&home.join("cache"), "never-cached-marker"),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        files_containing(remote.path(), "never-cached-marker"),
        Vec::<PathBuf>::new()
    );
    assert!(
        !files_containing(remote.path(), "fine").is_empty()
            || std::fs::read_dir(remote.path())?.next().is_some(),
        "the dep was uploaded, so the remote was written"
    );
    Ok(())
}

#[tokio::test]
async fn failure_log_does_not_move_hashes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo hashes; exit 1")"#,
    );
    let hashin = |engine: Arc<Engine>| async move {
        let rs = engine.new_state();
        anyhow::Ok(engine.meta(rs, &parse_addr("//p:t")?).await?.hashin)
    };
    let before = hashin(ws.engine.clone()).await?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert!(slot_exists(&ws.engine, "//p:t"));
    let after = hashin(ws.reopen()?).await?;
    assert_eq!(before, after);
    Ok(())
}

/// A BUILD file whose `//p:t` depends on files outside the workspace, which no
/// hash sees. `<ctl>/fail` makes it print the contents of that file and fail.
/// `<ctl>/noout` makes it exit 0 without its output.
fn toggled(ws: &Workspace, ctl: &Path, cache: bool) {
    let c = ctl.display();
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "t", driver = "bash", out = "o.txt", cache = {cache},
       run = "if [ -f {c}/fail ]; then cat {c}/fail; exit 1; fi; [ -f {c}/noout ] || echo ok > o.txt")"#,
            cache = if cache { "True" } else { "False" },
        ),
    );
}

#[tokio::test]
async fn failure_slot_cleared_when_target_reruns() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "rerun-marker\n")?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert!(slot_exists(&ws.engine, "//p:t"));
    std::fs::remove_file(ctl.path().join("fail"))?;
    ws.run("//p:t").await?;
    assert!(!slot_exists(&ws.engine, "//p:t"));
    Ok(())
}

#[tokio::test]
async fn failure_slot_cleared_on_cache_hit() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), true);
    ws.run("//p:t").await?;
    // A forced rerun at the same revision fails, as one from another process
    // would.
    std::fs::write(ctl.path().join("fail"), "hit-marker\n")?;
    let forced = ResultOptions {
        force: true,
        ..Default::default()
    };
    failures(&ws.engine, "//p:t", &forced).await?;
    assert!(slot_exists(&ws.engine, "//p:t"));
    // A fresh engine (a later `heph`) hits the cache, and clears it.
    let later = ws.reopen()?;
    let rs = later.new_state();
    later
        .clone()
        .result_addr(
            rs,
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert!(!slot_exists(&later, "//p:t"));
    Ok(())
}

/// A rerun that fails and prints nothing replaces the slot with one that has
/// no `log.txt`. The slot must still be filled. Otherwise the old run's log
/// would stay, and heph would show it as the new run's log.
#[tokio::test]
async fn rerun_failing_without_output_replaces_the_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "first-marker\n")?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert!(slot_exists(&ws.engine, "//p:t"));
    std::fs::remove_file(ctl.path().join("fail"))?;
    std::fs::write(ctl.path().join("noout"), "")?;
    let f = failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert!(!render(&f).contains("first-marker"), "{}", render(&f));
    let addr = parse_addr("//p:t")?;
    let slots = ws.engine.failure_slots();
    // Its manifest says that the run wrote nothing. So the slot is complete
    // with no other file, and the read does not wait for the claim's
    // `diagnostic.json`.
    assert!(slots.read(&addr).is_some(), "the rerun filled the slot");
    assert_eq!(slot_log(&ws.engine, "//p:t"), None);
    assert_eq!(
        files_containing(&slots.slot_dir(&addr), "first-marker"),
        Vec::<PathBuf>::new()
    );
    Ok(())
}

#[tokio::test]
async fn failure_slot_replaced_on_refailure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "marker-one\n")?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    std::fs::write(ctl.path().join("fail"), "marker-two\n")?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert_eq!(
        slot_log(&ws.engine, "//p:t").as_deref(),
        Some("marker-two\n")
    );
    let names: Vec<String> = std::fs::read_dir(ws.engine.failure_slots().root())?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names.len(), 1, "one slot, no temporaries: {names:?}");
    Ok(())
}

#[tokio::test]
async fn failure_slot_per_variant() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo variant ${param:v}; exit 1",
    params = {"v": heph.core.param(default = "0")})"#,
    );
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    failures(&ws.engine, "//p:t@v=1", &ResultOptions::default()).await?;
    let slots = ws.engine.failure_slots();
    let (plain, variant) = (parse_addr("//p:t")?, parse_addr("//p:t@v=1")?);
    assert_ne!(slots.slot_dir(&plain), slots.slot_dir(&variant));
    assert_eq!(
        slots.read(&plain).map(|m| m.slot_for),
        Some(SlotFor::target(&plain))
    );
    assert_eq!(
        slots.read(&variant).map(|m| m.slot_for),
        Some(SlotFor::target(&variant))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_failures_same_target_slot_never_mixed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Each run prints its own id on every line.
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", cache = False,
       run = "id=$$; for i in $(seq 1 200); do echo run-$id; done; exit 1")"#,
    );
    let other = ws.reopen()?;
    let opts = ResultOptions::default();
    let (fa, fb) = tokio::join!(
        failures(&ws.engine, "//p:t", &opts),
        failures(&other, "//p:t", &opts)
    );
    let homogeneous = |s: &str| {
        let mut lines = s.lines().filter(|l| l.contains("run-"));
        let first = lines
            .next()
            .map(|l| l.rsplit('│').next().unwrap_or(l).trim().to_string());
        lines.all(|l| Some(l.rsplit('│').next().unwrap_or(l).trim().to_string()) == first)
    };
    // A box reads the slot by its fill id. The run whose slot was replaced
    // says so, and does not show the lines of the other run. The run that kept
    // its slot shows its own lines.
    let mut shown = 0;
    for f in [fa?, fb?] {
        let out = render(&f);
        if out.contains("log replaced by a newer failed run") {
            assert!(!out.contains("run-"), "{out}");
            continue;
        }
        assert!(out.contains("run-"), "{out}");
        assert!(homogeneous(&out), "a box mixes two runs: {out}");
        shown += 1;
    }
    assert!(shown >= 1, "the slot's own run shows its log");
    let log = slot_log(&ws.engine, "//p:t").expect("a complete slot");
    assert_eq!(log.lines().count(), 200);
    assert!(homogeneous(&log), "the slot mixes two runs");
    Ok(())
}

/// One request has many callers of one failing target, directly and through
/// groups, on a multi-threaded runtime. The target runs once and its slot is
/// filled once. The failure of every caller names the same complete slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_fill_under_concurrent_callers() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    let c = ctl.path().display();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "t", driver = "bash", cache = False, failure_out = "report.txt",
       run = "printf x >> {c}/runs; printf run-$$ > report.txt; echo run-$$; exit 1")
target(name = "g1", driver = "group", deps = [":t"])
target(name = "g2", driver = "group", deps = [":t", ":g1"])
"#
        ),
    );
    let rs = ws.engine.new_state();
    let opts = ResultOptions::default();
    let mut callers = tokio::task::JoinSet::new();
    for name in ["t", "g1", "t", "g2", "t", "g1", "g2", "t"] {
        let (engine, rs, opts) = (ws.engine.clone(), rs.clone(), opts.clone());
        let addr = parse_addr(&format!("//p:{name}"))?;
        callers.spawn(async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &opts)
                .await
                .map(|_| ())
        });
    }
    while let Some(res) = callers.join_next().await {
        assert!(res?.is_err(), "every caller sees the failure");
    }
    assert_eq!(std::fs::read_to_string(ctl.path().join("runs"))?, "x");
    assert_eq!(ws.engine.failure_slots().fills(), 1);

    let addr = parse_addr("//p:t")?;
    let slots = ws.engine.failure_slots();
    assert!(slots.read(&addr).is_some(), "a complete slot");
    let out = slots.slot_dir(&addr).join(heph::engine::failure_slot::OUT);
    let log = slot_log(&ws.engine, "//p:t").expect("the log");
    let report = std::fs::read_to_string(out.join("p/report.txt"))?;
    assert_eq!(format!("{report}\n"), log, "the log and out/ are one run's");
    let names: Vec<String> = std::fs::read_dir(slots.root())?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names.len(), 1, "one slot, no temporaries: {names:?}");
    let failures = rs.take_failures();
    let mine: Vec<_> = failures.iter().filter(|f| f.addr == addr).collect();
    assert!(!mine.is_empty());
    for f in mine {
        assert_eq!(f.outputs.as_deref(), Some(out.as_path()));
    }
    Ok(())
}

#[tokio::test]
async fn credential_target_failure_has_no_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", out = {"credential": "cred.json"}, cache = False,
       run = ["echo producer-marker", "exit 4"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    let f = failures(&ws.engine, "//app:a", &ResultOptions::default()).await?;
    assert!(!slot_exists(&ws.engine, "//auth:fetch"));
    // The failed producer's sandbox is removed: the files of a target that
    // produces credential material must not stay after its failure.
    let sandbox = ws.engine.home.join("sandbox/auth/__target_fetch");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while sandbox.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the failed material sandbox was never removed: {}",
            sandbox.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !ws.engine.failure_slots().root().exists()
            || std::fs::read_dir(ws.engine.failure_slots().root())?
                .next()
                .is_none(),
        "no slot for anything"
    );
    // The consumer's box does not have the producer's tail, because the
    // credential layer passes on the producer's failure as a message. The
    // engine's `material_target_keeps_tail_in_memory` covers the in-memory
    // tail of a material target.
    let out = render(&f);
    assert!(!out.contains("full log:"), "{out}");
    Ok(())
}

/// A credential producer's failure keeps the tail of its log in memory, never
/// on disk. The tail is the end of the log, in whole lines, and the record
/// says that it was cut (`truncated`). The 8 KiB cap on a record holds for it
/// too.
#[tokio::test]
async fn credential_target_tail_from_memory() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // 400 lines of 64 bytes are ~25 KiB: over the cap of a record, under the
    // cap of a tail.
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", out = {"credential": "cred.json"}, cache = False,
       run = ["for ((i = 1; i <= 400; i++)); do printf 'producer-line-%04d-%045d\n' $i 0; done", "exit 4"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    let f = failures(&ws.engine, "//app:a", &ResultOptions::default()).await?;
    assert!(!slot_exists(&ws.engine, "//auth:fetch"), "no log on disk");
    let tails: Vec<_> = f
        .iter()
        .filter_map(|f| {
            let log = f.record.log.as_ref()?;
            Some((f, log, log.memory_tail.as_deref()?))
        })
        .collect();
    let [(failure, log, tail)] = tails.as_slice() else {
        panic!(
            "one record with an in-memory tail: {:#?}",
            f.iter().map(|f| &f.record).collect::<Vec<_>>()
        );
    };
    assert_eq!(log.path, None, "the tail is the only copy: {log:?}");
    assert!(
        tail.len() <= hcore::failure::RECORD_CAP,
        "{} bytes, over the record cap",
        tail.len()
    );
    assert!(
        tail.ends_with(&format!("producer-line-0400-{:045}", 0)),
        "the end is kept: {tail}"
    );
    assert!(
        tail.starts_with("producer-line-"),
        "whole lines: {}",
        tail.get(..80).unwrap_or(tail)
    );
    assert!(!tail.contains("producer-line-0001-"), "the head is cut");
    assert!(
        failure.record.diagnostic.truncated,
        "the record says it was cut"
    );
    assert!(failure.record.text_len() <= hcore::failure::RECORD_CAP);
    // What a renderer reads is that tail, from memory.
    let read = crate::common::failure_tail(failure).expect("the tail");
    assert_eq!(read.text.lines().last(), tail.lines().last());
    Ok(())
}

#[tokio::test]
async fn dep_failure_shows_dep_log() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "dep", driver = "bash", run = "echo dep-marker; exit 2", out = "d.txt")
target(name = "top", driver = "bash", deps = ["//p:dep"], run = "true")
"#,
    );
    let f = failures(&ws.engine, "//p:top", &ResultOptions::default()).await?;
    let dep = f
        .iter()
        .find(|f| f.addr.format() == "//p:dep")
        .expect("the dep's failure");
    let out = render(std::slice::from_ref(dep));
    assert!(out.contains("│ dep-marker"), "{out}");
    let path = ws
        .engine
        .failure_slots()
        .slot_dir(&parse_addr("//p:dep")?)
        .join("log.txt");
    assert!(
        out.contains(&format!("full log: {}", path.display())),
        "{out}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// A record's log reference, read back
// ---------------------------------------------------------------------------

/// `addr`'s recorded log reference.
fn log_ref(f: &[Arc<TargetFailure>], addr: &str) -> LogRef {
    f.iter()
        .find(|f| f.addr.format() == addr)
        .and_then(|f| f.record.log.clone())
        .expect("the failure records a log reference")
}

/// The text of a read that streams. Any other read fails the test.
fn streamed(read: TailRead) -> String {
    assert!(
        matches!(read, TailRead::Stream(_) | TailRead::CannotTell(_)),
        "expected a stream, got {read:?}"
    );
    let open = match read {
        TailRead::Stream(open) | TailRead::CannotTell(open) => Some(open),
        _ => None,
    }
    .expect("a stream");
    let mut out = Vec::new();
    open.stream(&mut out).expect("stream the tail");
    String::from_utf8(out).expect("utf-8")
}

fn read(log: &LogRef) -> TailRead {
    open_tail(log, 100, 64 * 1024)
}

/// Rewrites the slot manifest of `addr` as an older heph writes it: with no
/// fill id. It first waits for every claim write, so that none races with the
/// rewrite.
async fn strip_fill_id(engine: &Engine, addr: &str) {
    engine.failure_slots().writes_drained().await;
    let path = engine
        .failure_slots()
        .slot_dir(&parse_addr(addr).expect("addr"))
        .join("manifest.json");
    let mut m: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("manifest")).expect("json");
    m.as_object_mut().expect("object").remove("fill_id");
    std::fs::write(&path, serde_json::to_vec(&m).expect("json")).expect("rewrite");
}

/// A record whose slot was filled again by a newer failed run says so, and
/// the newer record still reads its own log.
#[tokio::test]
async fn slot_replaced_says_newer_failed_run() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "marker-one\n")?;
    let first = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    std::fs::write(ctl.path().join("fail"), "marker-two\n")?;
    let second = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    assert_ne!(first.fill_id, second.fill_id);
    assert!(
        matches!(read(&first), TailRead::Replaced),
        "{:?}",
        read(&first)
    );
    assert_eq!(streamed(read(&second)), "marker-two");
    Ok(())
}

/// A record whose slot a passing run cleared says the log was cleared.
#[tokio::test]
async fn slot_cleared_says_cleared() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "cleared-marker\n")?;
    let log = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    std::fs::remove_file(ctl.path().join("fail"))?;
    let rs = ws.engine.new_state();
    ws.engine
        .clone()
        .result_addr(
            rs,
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert!(!slot_exists(&ws.engine, "//p:t"));
    assert!(matches!(read(&log), TailRead::Cleared), "{:?}", read(&log));
    Ok(())
}

/// Neither the record nor the slot names a fill, because an older heph wrote
/// them. The log is shown, but heph does not say which run wrote it.
#[tokio::test]
async fn slot_without_fill_id_cannot_tell() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo old-heph-marker; exit 1")"#,
    );
    let mut log = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    strip_fill_id(&ws.engine, "//p:t").await;
    log.fill_id = None;
    let read = read(&log);
    assert!(matches!(read, TailRead::CannotTell(_)), "{read:?}");
    assert_eq!(streamed(read), "old-heph-marker");
    Ok(())
}

/// The record names its fill and the slot names none, because an older heph
/// filled the slot later. The log is not the record's.
#[tokio::test]
async fn slot_without_fill_id_where_record_has_one_reads_replaced() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo marker; exit 1")"#,
    );
    let log = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    assert!(log.fill_id.is_some());
    strip_fill_id(&ws.engine, "//p:t").await;
    assert!(matches!(read(&log), TailRead::Replaced), "{:?}", read(&log));
    Ok(())
}

/// A log that is opened before its slot is replaced streams the bytes it
/// opened. Those are from the record's own run, never from the newer one.
#[tokio::test]
async fn slot_replaced_after_open_streams_the_old_fd() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    toggled(&ws, ctl.path(), false);
    std::fs::write(ctl.path().join("fail"), "marker-one\n")?;
    let log = log_ref(
        &failures(&ws.engine, "//p:t", &ResultOptions::default()).await?,
        "//p:t",
    );
    let TailRead::Stream(open) = read(&log) else {
        panic!("the record's own log streams");
    };
    std::fs::write(ctl.path().join("fail"), "marker-two\n")?;
    failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    assert_eq!(
        slot_log(&ws.engine, "//p:t").as_deref(),
        Some("marker-two\n")
    );
    let mut out = Vec::new();
    open.stream(&mut out)?;
    assert_eq!(String::from_utf8(out)?, "marker-one");
    Ok(())
}

/// A BUILD file that does not evaluate keeps a slot of its own, keyed by the
/// file. The slot has `diagnostic.json` and a manifest, which names the file
/// and the package it was reached through, and has no revision. No target
/// gets a slot.
#[tokio::test]
async fn eval_failure_leaves_a_slot_with_diagnostic_json() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("d", "target(name = \"t\"\nbroken(\n");
    failures(&ws.engine, "//d:t", &ResultOptions::default()).await?;
    ws.engine.failure_slots().writes_drained().await;
    let slots = ws.engine.failure_slots();
    let m = slots.read_file("d/BUILD").expect("the file's slot");
    assert_eq!(m.slot_for, SlotFor::file("d/BUILD"));
    assert_eq!(m.hashin, None);
    assert_eq!(m.packages, ["d"]);
    let rec = hcore::failure_log::read_diagnostic(&slots.file_slot_dir("d/BUILD"))
        .expect("diagnostic.json");
    assert_eq!(rec.diagnostic.stage, hcore::diagnostic::Stage::Eval);
    assert!(!slot_exists(&ws.engine, "//d:t"));
    Ok(())
}

/// A loaded `.bzl` that does not evaluate keeps a slot that names the provider
/// that failed on it. The real `get` path records that provider
/// (`InProvider`). Once the file is fixed, a target of a package that loads it
/// resolves from that provider and clears the slot. The target does not have
/// to be declared in the `.bzl`: here it is declared in the BUILD file.
#[tokio::test]
async fn a_fixed_bzl_clears_its_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("lib/defs.bzl", "X = broken(\n");
    ws.write_build_file(
        "d",
        "load(\"//lib/defs.bzl\", \"X\")\n\ntarget(name = \"t\", driver = \"bash\", run = \"true\")\n",
    );
    failures(&ws.engine, "//d:t", &ResultOptions::default()).await?;
    ws.engine.failure_slots().writes_drained().await;
    let slots = ws.engine.failure_slots();
    let m = slots.read_file("lib/defs.bzl").expect("the .bzl's slot");
    assert_eq!(m.packages, ["d"]);
    assert!(
        slots.read_file("d/BUILD").is_none(),
        "the culprit is the .bzl"
    );

    // Fix the file, then act as a later `heph`. That takes a fresh engine,
    // because the provider keeps its evaluations for one invocation.
    ws.write_file("lib/defs.bzl", "X = 1\n");
    let later = ws.reopen()?;
    let spec = Arc::clone(&later)
        .get_spec(later.new_state(), &parse_addr("//d:t")?)
        .await?;
    assert_eq!(
        m.provider.as_deref(),
        Some(spec.provider.as_str()),
        "the slot names the provider the target resolves from"
    );
    assert_eq!(spec.source.as_ref().map(|s| s.file()), Some("d/BUILD"));
    Arc::clone(&later)
        .result_addr(
            later.new_state(),
            &parse_addr("//d:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    later.failure_slots().writes_drained().await;
    assert!(
        later.failure_slots().read_file("lib/defs.bzl").is_none(),
        "fixing the .bzl cleared its slot"
    );
    Ok(())
}

/// A run that fails and prints nothing still fills a slot. The slot has no
/// `log.txt`, and the record names no log.
#[tokio::test]
async fn empty_log_failure_fills_a_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "exit 3")"#,
    );
    let f = failures(&ws.engine, "//p:t", &ResultOptions::default()).await?;
    let f = f
        .iter()
        .find(|f| f.addr.format() == "//p:t")
        .expect("the failure");
    assert!(f.record.log.is_none(), "{f:?}");
    assert!(f.log.is_none(), "{f:?}");
    // Its manifest says that the run wrote nothing, so the read does not wait
    // for the claim's `diagnostic.json`.
    let slot = ws
        .engine
        .failure_slots()
        .read(&parse_addr("//p:t")?)
        .expect("a filled slot");
    assert!(slot.fill_id.is_some() && slot.wrote_nothing, "{slot:?}");
    assert_eq!(slot_log(&ws.engine, "//p:t"), None);
    ws.engine.failure_slots().writes_drained().await;
    assert!(
        hcore::failure_log::read_diagnostic(
            &ws.engine.failure_slots().slot_dir(&parse_addr("//p:t")?)
        )
        .is_some(),
        "the claim's diagnostic joined the slot"
    );
    Ok(())
}
