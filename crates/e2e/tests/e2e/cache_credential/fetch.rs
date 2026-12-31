//! A cache credential's fetch as an engine execution: warm starts, `-j 1`, a
//! failing tool, a failing or cancelled command, and a sign-in while the cache
//! it unlocks is unreachable.
//!
//! The credential's one source runs [`CLI`], built by `//tools:cli` from a
//! script the test writes, so a test counts tool builds and command runs.

use super::*;
use heph::engine::request_state::RequestState;
use std::time::Instant;

/// The tool CLI's name: on no host's PATH.
const CLI: &str = "heph-e2e-cache-fetch-cli";

/// The counters of the tool fixture.
struct Tool {
    /// One line per build of `//tools:cli`.
    built: PathBuf,
    /// One line per run of the CLI (sign-ins included).
    ran: PathBuf,
    /// One line per `CLI login`.
    logged_in: PathBuf,
    /// The pid of the CLI's last run.
    pid: PathBuf,
}

/// `//auth:cache`, whose one source runs [`CLI`] from `//tools:cli` and signs
/// in with `CLI login`. The CLI runs `body` and then prints the bearer
/// [`TOKEN`]; `build` is prepended to the tool's build command.
fn write_tool_credential(ws: &Workspace, body: &str, build: &str) -> Tool {
    let root = ws.dir.path();
    let tool = Tool {
        built: root.join("tool-built"),
        ran: root.join("cli-ran"),
        logged_in: root.join("cli-logged-in"),
        pid: root.join("cli-pid"),
    };
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{ran}'\necho $$ > '{pid}'\n\
             if [ \"$1\" = login ]; then echo x >> '{logged_in}'; exit 0; fi\n\
             {body}\nprintf '{{\"token\":\"{TOKEN}\",\"exp\":3600}}'\n",
            ran = tool.ran.display(),
            pid = tool.pid.display(),
            logged_in = tool.logged_in.display(),
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "{build}echo x >> {built}; cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built = tool.built.display()
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"token": "token"}}, expires = "exp",
                                 tools = ["//tools:cli"], login = [["{CLI}", "login"]])],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    tool
}

/// Every target of `//pkg` on one batch request (what `heph run` drives),
/// under [`BOUND`]. Returns the batch, its events and the failures the
/// request recorded for its report.
async fn run_batch(
    engine: &Arc<Engine>,
) -> anyhow::Result<(
    heph::engine::BatchResult,
    Vec<heph::engine::event::BuildEvent>,
    Vec<Arc<heph::engine::error::TargetFailure>>,
)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let pkg = heph::htmatcher::Matcher::Package(heph::htpkg::PkgBuf::from("pkg"));
    let res = tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result(
            Arc::clone(&rs),
            &pkg,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the batch hung")??;
    let failures = rs.failures();
    common::drain(rs).await;
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    Ok((res, events, failures))
}

/// [`assert_reported_once`], for a culprit only the cache's credential needed:
/// its report says so.
fn assert_stopped_by(
    engine: &Arc<Engine>,
    events: &[heph::engine::event::BuildEvent],
    failures: &[Arc<heph::engine::error::TargetFailure>],
    culprit: &str,
    says: &str,
) -> anyhow::Result<()> {
    assert_reported_once(engine, events, failures, culprit, says)?;
    let hints: Vec<&str> = failures
        .iter()
        .flat_map(|f| &f.record.diagnostic.hints)
        .map(|h| h.text.as_str())
        .collect();
    assert!(
        hints
            .iter()
            .any(|h| h.contains(CACHE) && h.contains(CREDENTIAL)),
        "a hint says what needed it: {hints:?}"
    );
    Ok(())
}

/// Asserts the one failure of a run that failed because of a target behind the
/// cache's credential. The failure is `culprit`, in the report and in its
/// failure slot, with `says` in its log. The state of the cache is unchanged,
/// and nothing about the cache is announced.
fn assert_reported_once(
    engine: &Arc<Engine>,
    events: &[heph::engine::event::BuildEvent],
    failures: &[Arc<heph::engine::error::TargetFailure>],
    culprit: &str,
    says: &str,
) -> anyhow::Result<()> {
    let [failure] = failures else {
        anyhow::bail!("one failure for the report, not {}", failures.len());
    };
    assert_eq!(failure.addr.format(), culprit);
    let log = failure.log.as_ref().context("the culprit's log")?;
    let path = log.path().context("a log on disk")?;
    assert!(std::fs::read_to_string(path)?.contains(says));
    assert!(
        engine.failure_slots().read(&failure.addr).is_some(),
        "`heph inspect failure` finds it"
    );
    assert_eq!(state(engine), Some(CacheCredentialState::NotBootstrapped));
    assert!(disabled_events(events).is_empty(), "no warning");
    // A culprit that another target announced first still ends, as a duplicate.
    let announced = events
        .iter()
        .filter(|e| {
            e.fetch.is_none()
                && matches!(&e.kind,
                    BuildEventKind::ResultEnd { addr, error: Some(_), duplicate: false, .. }
                        if addr.format() == culprit)
        })
        .count();
    assert_eq!(announced, 1, "the culprit fails once, as the run's own");
    Ok(())
}

/// Run `addr` in `rs`, under [`BOUND`]; the caller drains `rs`.
async fn run_in(engine: &Arc<Engine>, rs: &Arc<RequestState>, addr: &str) -> anyhow::Result<()> {
    let addr = heph::htaddr::parse_addr(addr)?;
    tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result_addr(
            Arc::clone(rs),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the run hung")??;
    Ok(())
}

/// The second invocation finds the material in the store. Before its first
/// authenticated request it spawns nothing: no tool build and no command. The
/// target itself is a remote hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_bootstrap_spawns_nothing() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "", "");
    write_targets(&ws, &["t"]);

    let cold = run(&ws.engine, "//pkg:t").await?;
    assert_eq!((lines(&tool.built), lines(&tool.ran)), (1, 1));
    let cold_requests = server.seen().len();

    forget_local(&ws)?;
    let warm_engine = ws.reopen()?;
    let warm = run(&warm_engine, "//pkg:t").await?;
    assert_eq!(warm, cold, "the target is a remote hit, not a re-run");
    assert_eq!(
        (lines(&tool.built), lines(&tool.ran)),
        (1, 1),
        "the warm start built no tool and ran no command"
    );
    assert_eq!(state(&warm_engine), Some(CacheCredentialState::Enabled));
    let seen = server.seen();
    let warm_seen = seen.get(cold_requests..).unwrap_or_default();
    assert!(
        !warm_seen.is_empty() && unauthorized(warm_seen).is_empty(),
        "the warm start's first request already carries the stored bearer: {warm_seen:?}"
    );
    Ok(())
}

/// A command that fails runs once, for all the targets that miss at the same
/// time and for the next request. The tool builds once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_acquire_runs_the_cli_once() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "echo 'signed out' >&2; exit 3", "");
    write_targets(&ws, &["t0", "t1", "t2", "t3"]);

    let together = run_together(&ws.engine, &["//pkg:t0", "//pkg:t1", "//pkg:t2"]).await?;
    assert!(together.iter().all(|o| !o.trim().is_empty()));
    run(&ws.engine, "//pkg:t3").await?;
    assert_eq!(lines(&tool.ran), 1, "one command run");
    assert_eq!(lines(&tool.built), 1, "one tool build");
    match state(&ws.engine) {
        Some(CacheCredentialState::Disabled { phase, .. }) => {
            assert_eq!(phase.as_str(), "acquire");
        }
        other => panic!("the cache is disabled: {other:?}"),
    }
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// Under `-j 1` the fetch's tool build gets the one slot. The requester waits
/// for it and holds no lock and no slot, so the run completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fetch_completes_under_j1() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches_and_parallelism(vec![server.cache(true)], 1);
    let tool = write_tool_credential(&ws, "", "");
    write_targets(&ws, &["t0", "t1"]);

    let outs = run_together(&ws.engine, &["//pkg:t0", "//pkg:t1"]).await?;
    assert!(outs.iter().all(|o| !o.trim().is_empty()), "{outs:?}");
    assert_eq!((lines(&tool.built), lines(&tool.ran)), (1, 1));
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(
        unauthorized(&server.seen()).is_empty(),
        "{:?}",
        server.seen()
    );
    Ok(())
}

/// The fetch's tool fails to build. That is a failed target, not a
/// failed sign-in: both targets that needed the cache fail as its dependents,
/// and the report has the tool, once, with its log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_fetch_tool_build_fails_the_run() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "", "echo 'no compiler' >&2; exit 1; ");
    write_targets(&ws, &["t0", "t1"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!(
        (batch.ok.len(), batch.errors.len()),
        (0, 2),
        "both targets needed the cache"
    );
    assert_eq!(lines(&tool.ran), 0, "the command never ran");
    assert_stopped_by(&ws.engine, &events, &failures, "//tools:cli", "no compiler")?;
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// The target that fails is two levels below the tool. The report names
/// it, not the tool or the credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_below_the_fetch_tool_fails_the_run() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "", "");
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "base", driver = "bash", out = "base",
       run = "echo 'no network' >&2; exit 1")
target(name = "lib", driver = "bash", out = "lib", deps = ":base", run = "cp $SRC $OUT")
target(name = "cli", driver = "bash", out = "{CLI}", deps = ":lib", run = "cp $SRC $OUT")
"#
        ),
    );
    write_targets(&ws, &["t"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!((batch.ok.len(), batch.errors.len()), (0, 1));
    assert_eq!(lines(&tool.ran), 0, "the command never ran");
    assert_stopped_by(&ws.engine, &events, &failures, "//tools:base", "no network")?;

    // What the user reads: what failed, why it was built, a way around it (with
    // the complete YAML), and the log.
    let shown = heph::commands::errors::render_failures_to_string(&failures, false);
    let (head, _paths) = shown.split_once("  full log: ").context("a log row")?;
    assert_eq!(
        head,
        "\
✗ //tools:base · exit status 1
  built for //auth:cache, the credential of the remote cache `shared`
  to build without that cache, put `caches: {shared: {read: false, write: false}}` in nocache.hephconfig and run with HEPH_PROFILES=nocache
  reached by: //pkg:t → //auth:cache → //tools:cli → //tools:lib → //tools:base
  took down: //tools:lib, //tools:cli, //pkg:t
    ╭─[log · 1 line]
  1 │ no network
    ╰────
"
    );
    Ok(())
}

/// Every target is a local hit, so none needs the cache, and a tool that does
/// not build fails nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_hits_do_not_fail_for_a_broken_fetch_tool() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::new();
    let tool = write_tool_credential(&ws, "", "exit 1; ");
    write_targets(&ws, &["t0", "t1"]);
    run_together(&ws.engine, &["//pkg:t0", "//pkg:t1"]).await?;

    let engine = ws.reopen_with_remote_caches(vec![server.cache(true)])?;
    let (batch, events, failures) = run_batch(&engine).await?;
    assert_eq!((batch.ok.len(), batch.errors.len()), (2, 0));
    assert!(failures.is_empty());
    assert!(
        events.iter().all(|e| e.fetch.is_none()),
        "nothing ran for a fetch"
    );
    assert_eq!(lines(&tool.ran), 0);
    assert_eq!(state(&engine), Some(CacheCredentialState::NotBootstrapped));
    Ok(())
}

/// A source is chosen before its tools build, so a tool that fails does not
/// fall back to the next source. Otherwise a sign-in that works would hide the
/// failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_fetch_tool_does_not_fall_back_to_the_next_source() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    write_tool_credential(&ws, "", "echo 'no compiler' >&2; exit 1; ");
    let second = ws.dir.path().join("second-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"token": "token"}}, tools = ["//tools:cli"]),
                  heph.auth.exec(["sh", "-c", "echo x >> {second}; printf '{{\"token\":\"{TOKEN}\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            second = second.display()
        ),
    );
    write_targets(&ws, &["t"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!((batch.ok.len(), batch.errors.len()), (0, 1));
    assert_eq!(lines(&second), 0, "the second source never ran");
    assert_stopped_by(&ws.engine, &events, &failures, "//tools:cli", "no compiler")
}

/// A cache turned off for both reads and writes needs no credential, so its
/// broken tool stops nothing while another cache is in use. The failure report
/// suggests this to the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cache_turned_off_fetches_no_credential() -> anyhow::Result<()> {
    let (off, on) = (KvServer::requiring_bearer(401)?, KvServer::open()?);
    let ws = Workspace::with_remote_caches(vec![
        RemoteCacheDef {
            read: false,
            write: false,
            ..off.cache(true)
        },
        RemoteCacheDef {
            name: "other".to_owned(),
            ..on.cache(false)
        },
    ]);
    write_tool_credential(&ws, "", "exit 1; ");
    write_targets(&ws, &["t"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!((batch.ok.len(), batch.errors.len()), (1, 0));
    assert!(failures.is_empty());
    assert!(
        events.iter().all(|e| e.fetch.is_none()),
        "nothing ran for a fetch"
    );
    assert!(on.objects() > 0, "the other cache is in use");
    assert!(off.seen().is_empty(), "{:?}", off.seen());
    Ok(())
}

/// The target that produces the credential (`sources = [<target>]`) fails. It
/// is a failed target too, reported under its own address. It has no log,
/// because its output is material.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_producer_of_the_credential_fails_the_run() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    ws.write_build_file(
        "auth",
        r#"target(name = "mint", driver = "bash", cache = False, out = {"credential": "c.json"},
       run = "exit 7")
target(name = "cache", driver = "auth.credential", sources = [":mint"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    write_targets(&ws, &["t0", "t1"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!((batch.ok.len(), batch.errors.len()), (0, 2));
    let failed: Vec<String> = failures.iter().map(|f| f.addr.format()).collect();
    assert_eq!(failed, ["//auth:mint"]);
    assert!(disabled_events(&events).is_empty(), "no warning");
    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped)
    );
    Ok(())
}

/// A fetch starts the build of a tool that the user also asked for. The tool
/// fails once, for the fetch and for the request, and is reported once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_requested_tool_that_failed_under_a_fetch_is_reported_once() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let started = ws.dir.path().join("tool-started");
    write_tool_credential(
        &ws,
        "",
        &format!(
            "echo x >> {}; sleep 1; echo 'no compiler' >&2; exit 1; ",
            started.display()
        ),
    );
    write_targets(&ws, &["t"]);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let tool = async {
        while lines(&started) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        run_in(&ws.engine, &rs, "//tools:cli").await
    };
    let (needed, asked) = tokio::join!(run_in(&ws.engine, &rs, "//pkg:t"), tool);
    needed.expect_err("//pkg:t needed the cache");
    asked.expect_err("the tool failed");
    let failures = rs.failures();
    common::drain(rs).await;
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert_eq!(lines(&started), 1, "one build");
    assert_reported_once(&ws.engine, &events, &failures, "//tools:cli", "no compiler")
}

/// Whether process `pid` is alive.
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The fetch shares its requester's cancel token. Cancelling the requester
/// kills the fetch's running command, and no failure is remembered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_requester_kills_its_fetch_child() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "sleep 60", "");
    write_targets(&ws, &["t"]);

    let rs = ws.engine.new_state();
    let requester = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        let rs = Arc::clone(&rs);
        async move { run_in(&engine, &rs, "//pkg:t").await }
    });
    let deadline = Instant::now() + BOUND;
    let pid = loop {
        let pid = std::fs::read_to_string(&tool.pid).unwrap_or_default();
        if !pid.trim().is_empty() {
            break pid.trim().to_owned();
        }
        assert!(Instant::now() < deadline, "the command never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(alive(&pid), "the command runs");
    rs.ctoken().cancel();
    let cancelled = tokio::time::timeout(BOUND, requester)
        .await
        .context("the cancelled requester hung")??;
    assert!(cancelled.is_err(), "the requester was cancelled");
    drop(rs);

    let deadline = Instant::now() + Duration::from_secs(20);
    while alive(&pid) {
        assert!(
            Instant::now() < deadline,
            "the fetch's command {pid} outlived its requester"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped),
        "nothing remembered"
    );
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// `heph auth login` builds the source's tools and runs its sign-in while the
/// cache that the credential unlocks is unreachable. Signing in never needs
/// that cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_login_works_with_the_authenticated_cache_unreachable() -> anyhow::Result<()> {
    // A port nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let unreachable = RemoteCacheDef {
        name: CACHE.to_owned(),
        uri: format!("http://127.0.0.1:{port}/cache"),
        read: true,
        write: true,
        concurrency: 4,
        endpoint: None,
        region: None,
        credential: Some(heph::htaddr::parse_addr(CREDENTIAL)?),
    };
    let ws = Workspace::with_remote_caches(vec![unreachable]);
    let tool = write_tool_credential(&ws, "", "");

    let addr = heph::htaddr::parse_addr(CREDENTIAL)?;
    let rs = ws.engine.new_state();
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr)
        .await?;
    let def = heph::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().context("one source")?;
    let argv = heph::engine::credential::source_login(source)
        .first()
        .context("one login")?
        .clone();
    let status = tokio::time::timeout(BOUND, ws.engine.run_login(&rs, &addr, source, &argv))
        .await
        .context("the sign-in hung")??;
    assert!(status.success(), "{status}");
    assert_eq!(lines(&tool.logged_in), 1, "the sign-in ran");
    assert_eq!(lines(&tool.built), 1, "with the tool built for it");
    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped),
        "the sign-in never touched the cache"
    );
    common::drain(rs).await;
    Ok(())
}
