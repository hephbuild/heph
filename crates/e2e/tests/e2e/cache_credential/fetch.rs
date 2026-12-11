//! A cache credential's fetch as an engine execution (D10, D13, D30, D32):
//! warm starts, `-j 1`, a failing tool, a failing or cancelled command, and a
//! sign-in with the cache it unlocks unreachable.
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
    usize,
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
    let failures = rs.failures().len();
    common::drain(rs).await;
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    Ok((res, events, failures))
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

/// D10 (stage 3 Tests): the second invocation finds the material in the
/// store. Before its first authenticated request it spawns nothing: no tool
/// build, no command, and the target itself is a remote hit.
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

/// D10, D37: a command that fails runs once, for every target that missed
/// at once and for the next request; the tool builds once.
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

/// D32: under `-j 1` the fetch's tool build gets the one slot; the requester
/// waits for it outside any lock and slot, so the run completes.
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

/// D30, D32, I12: the fetch's tool fails to build. The cache is turned off
/// with the login remedy, and that is all: the batch succeeds, the request
/// records no failure for its report, and the tool's build is on the run's
/// event stream under the fetch's typed scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_fetch_tool_build_does_not_fail_the_run() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, "", "echo 'no compiler' >&2; exit 1; ");
    write_targets(&ws, &["t0", "t1"]);

    let (batch, events, failures) = run_batch(&ws.engine).await?;
    assert_eq!(batch.ok.len(), 2, "both targets build locally");
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(failures, 0, "nothing for the failure report");
    assert_eq!(lines(&tool.ran), 0, "the command never ran");
    match state(&ws.engine) {
        Some(CacheCredentialState::Disabled { phase, remedy, .. }) => {
            assert_eq!(phase.as_str(), "acquire");
            assert_eq!(remedy, ["heph", "auth", "login", CREDENTIAL]);
        }
        other => panic!("the cache is disabled: {other:?}"),
    }
    assert_eq!(disabled_events(&events).len(), 1);

    let tool_ends: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ResultEnd { addr, error, .. } if addr.format() == "//tools:cli" => {
                Some((
                    error.is_some(),
                    e.fetch.as_ref().map(|f| f.credential.clone()),
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_ends,
        [(true, Some(CREDENTIAL.to_owned()))],
        "the tool's failed end, scoped to the fetch"
    );
    let unscoped_app = events.iter().any(|e| {
        matches!(&e.kind, BuildEventKind::ResultEnd { addr, .. } if addr.format().starts_with("//pkg:"))
            && e.fetch.is_none()
    });
    assert!(unscoped_app, "the targets' own events carry no fetch scope");
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// Whether process `pid` is alive.
fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// D30, D32: the fetch shares its requester's cancel token. Cancelling the
/// requester kills the fetch's running command; nothing is remembered.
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

/// D13: `heph auth login` builds the source's tools and runs its sign-in
/// with the cache the credential unlocks unreachable: signing in never needs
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
