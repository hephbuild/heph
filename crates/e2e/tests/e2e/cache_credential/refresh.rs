//! A credentialed cache whose material lapses during a run: the refresh in
//! place, the typed skips, and the memory of a failure.
//!
//! This is a child of `cache_credential`, for its [`KvServer`] and helpers.
//! Material lapses on the wall clock: the cell reads `SystemTime::now()`, and
//! there is no engine clock to move. So each fixture gives its material a
//! lifetime of a few seconds, and a target sleeps past it. The store's skew
//! margin is half the lifetime when that is shorter, so material of lifetime
//! `n` is usable for half of it. Its expiry is in whole Unix seconds, so it is
//! usable for between `(n - 1) / 2` and `n / 2` seconds after the source ran.
//!
//! `W` is the engine's `lapse_lock_wait`: how long a cache operation waits for
//! a refresh before it skips the cache.
//!
//! A credential helper has the same cases (lapse, busy, failed refresh), where
//! it exits 1 and names the credential. Those tests are in `credential_refresh`
//! and in the socket's unit tests (`credential_socket_tests.rs`).

use super::*;
use heph::engine::LockBackend;
use heph::engine::cache_credential::CacheSkipReason;
use heph::engine::credential::{Chain, CredentialLock};
use heph::engine::request_state::RequestState;
use std::collections::BTreeSet;
use std::time::Instant;

/// The tool CLI's name: on no host's PATH.
const CLI: &str = "heph-e2e-cache-refresh-cli";

/// The counters of the tool fixture.
struct Tool {
    /// One line per build of `//tools:cli`.
    built: PathBuf,
    /// One line per run of the CLI.
    ran: PathBuf,
}

/// `//auth:cache`, whose one source runs [`CLI`] from `//tools:cli`. The
/// `n`th run yields the bearer `tok-<n>`, lapsing `exp` seconds later.
fn write_tool_credential(ws: &Workspace, exp: u32) -> Tool {
    let built = ws.dir.path().join("tool-built");
    let ran = ws.dir.path().join("cli-ran");
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{ran}'\nn=0\nwhile read -r _; do n=$((n+1)); done < '{ran}'\n\
             printf '{{\"token\":\"tok-%s\",\"exp\":{exp}}}' \"$n\"\n",
            ran = ran.display()
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "echo x >> {built}; cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built = built.display()
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"token": "token"}}, expires = "exp",
                                 tools = ["//tools:cli"])],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    Tool { built, ran }
}

/// `//auth:cache`, a plain `sh` source yielding [`TOKEN`] that lapses `exp`
/// seconds after it ran. The source exits 4 if `<root>/fail` exists, and sleeps
/// 3s first if `<root>/slow` exists. `extra` is appended to the source's
/// arguments. Returns the run counter.
fn write_expiring_credential(ws: &Workspace, exp: u32, extra: &str) -> PathBuf {
    let root = ws.dir.path();
    let ran = root.join("cred-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {ran}; [ -e {slow} ] && sleep 3; [ -e {fail} ] && exit 4; printf '{{\"token\":\"{TOKEN}\",\"exp\":{exp}}}'"],
                                 fields = {{"token": "token"}}, expires = "exp"{extra})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran = ran.display(),
            slow = root.join("slow").display(),
            fail = root.join("fail").display(),
        ),
    );
    ran
}

/// `//pkg:<name>` for each `(name, secs)`: a cacheable bash target that
/// sleeps `secs`, then writes a random number.
fn write_sleeping_targets(ws: &Workspace, targets: &[(&str, u32)]) {
    let build: String = targets
        .iter()
        .map(|(n, secs)| {
            format!(
                "target(name = \"{n}\", driver = \"bash\", out = \"o.txt\",\n       \
                 run = \"sleep {secs}; echo $RANDOM$RANDOM$RANDOM > $OUT\")\n"
            )
        })
        .collect();
    ws.write_build_file("pkg", &build);
}

/// Run `addr` in `rs`, under [`BOUND`]; the caller drains `rs`.
async fn run_in(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &str,
) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let r = tokio::time::timeout(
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
    Ok(common::artifact_string(&r))
}

/// The distinct `Authorization` headers in `seen`.
fn bearers(seen: &[Seen]) -> BTreeSet<Option<String>> {
    seen.iter().map(|s| s.auth.clone()).collect()
}

fn skips(engine: &Engine, reason: CacheSkipReason) -> u64 {
    engine
        .remote_caches()
        .credential_skips(CACHE)
        .map_or(0, |skips| skips.get(reason))
}

/// Material put in the store by another `heph` process. `ws.engine` acquires it:
/// it builds the tool and runs the CLI once. The returned engine is the next
/// invocation: it finds the material in the store and keeps no sandbox for it.
/// At the returned `Instant`, material of lifetime `exp` has certainly lapsed.
async fn stored_by_another_process(
    ws: &Workspace,
    exp: u32,
) -> anyhow::Result<(Arc<Engine>, Instant)> {
    let addr = heph::htaddr::parse_addr(CREDENTIAL)?;
    tokio::time::timeout(
        BOUND,
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root()),
    )
    .await
    .context("the fetch hung")??;
    let lapsed = Instant::now() + Duration::from_millis(u64::from(exp) * 500 + 200);
    Ok((ws.reopen()?, lapsed))
}

/// Material that lapses during an upload is refreshed: its source runs again in
/// the sandbox that the first fetch kept. The upload sends the new material,
/// and nothing resolves through the engine, so the tool builds once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_material_is_refreshed_in_the_kept_sandbox() -> anyhow::Result<()> {
    let server = KvServer::open()?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    // Usable for 2.5-3s; the target outlives it.
    let tool = write_tool_credential(&ws, 6);
    write_sleeping_targets(&ws, &[("t", 4)]);

    run(&ws.engine, "//pkg:t").await?;

    assert_eq!(lines(&tool.ran), 2, "the first fetch, then one refresh");
    assert_eq!(lines(&tool.built), 1, "the refresh built nothing");
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    let seen = server.seen();
    let fresh = Some("Bearer tok-2".to_owned());
    assert!(
        seen.iter()
            .any(|s| s.method == "PUT" && s.auth == fresh && s.status == 201),
        "the upload carries the refreshed material: {seen:?}"
    );
    assert_eq!(
        bearers(&seen),
        BTreeSet::from([Some("Bearer tok-1".to_owned()), fresh]),
        "every request carries the first or the refreshed material"
    );
    assert_eq!(skips(&ws.engine, CacheSkipReason::LapsedUnderLock), 0);
    Ok(())
}

/// An engine took the material from the store and kept no sandbox. A lookup
/// under the write lock that finds the material lapsed skips the cache: no
/// request, no command, no tool. The next lookup before a lock is taken
/// fetches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cache_provider_never_fetches() -> anyhow::Result<()> {
    let server = KvServer::open()?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, 8);
    write_sleeping_targets(&ws, &[("a", 0), ("b", 0), ("c", 0)]);

    let (engine, lapsed) = stored_by_another_process(&ws, 8).await?;
    run(&engine, "//pkg:a").await?;
    assert_eq!(state(&engine), Some(CacheCredentialState::Enabled));
    assert_eq!(lines(&tool.ran), 1, "the store served the second engine");

    tokio::time::sleep_until(lapsed.into()).await;
    let before = server.seen().len();
    run(&engine, "//pkg:b").await?;
    let during = server.seen().split_off(before);
    assert!(during.is_empty(), "the lapsed lookup skipped: {during:?}");
    assert!(skips(&engine, CacheSkipReason::LapsedUnderLock) >= 1);
    assert_eq!(lines(&tool.ran), 1, "no command under the lock");
    assert_eq!(lines(&tool.built), 1, "no tool under the lock");
    assert_eq!(state(&engine), Some(CacheCredentialState::NotBootstrapped));

    run(&engine, "//pkg:c").await?;
    assert_eq!(lines(&tool.ran), 2, "the next pre-lock point fetched");
    assert_eq!(state(&engine), Some(CacheCredentialState::Enabled));
    let after = server.seen().split_off(before);
    assert!(
        after
            .iter()
            .all(|s| s.auth.as_deref() == Some("Bearer tok-2")),
        "{after:?}"
    );
    Ok(())
}

/// A request fetches once, but only until the material lapses. A lookup in the
/// request skips as `lapsed_under_lock` and resets the cache to
/// `NotBootstrapped`. Then the same request's next lookup before a lock is
/// taken fetches again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lapse_hands_the_cache_back_to_the_same_request() -> anyhow::Result<()> {
    let server = KvServer::open()?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, 8);
    write_sleeping_targets(&ws, &[("a", 0), ("b", 0), ("c", 0)]);

    let (engine, lapsed) = stored_by_another_process(&ws, 8).await?;
    let rs = engine.new_state();
    run_in(&engine, &rs, "//pkg:a").await?;
    assert_eq!(state(&engine), Some(CacheCredentialState::Enabled));

    tokio::time::sleep_until(lapsed.into()).await;
    run_in(&engine, &rs, "//pkg:b").await?;
    assert!(skips(&engine, CacheSkipReason::LapsedUnderLock) >= 1);
    assert_eq!(state(&engine), Some(CacheCredentialState::NotBootstrapped));

    run_in(&engine, &rs, "//pkg:c").await?;
    common::drain(rs).await;
    assert_eq!(lines(&tool.ran), 2, "the same request fetched again");
    assert_eq!(state(&engine), Some(CacheCredentialState::Enabled));
    Ok(())
}

/// The material comes from the store, and this engine has no sandbox for it. A
/// lapse during an upload skips the upload with `lapsed_under_lock`: no command
/// runs, no tool builds, and the lapsed material is not sent. For a helper, see
/// `credential_refresh::a_helper_refresh_with_no_kept_sandbox_fails_naming_the_credential`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lapse_with_no_kept_sandbox_never_resolves_under_a_lock() -> anyhow::Result<()> {
    let server = KvServer::open()?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let tool = write_tool_credential(&ws, 8);
    // Outlives the material's 3.5-4s.
    write_sleeping_targets(&ws, &[("slow", 5)]);

    let (engine, _) = stored_by_another_process(&ws, 8).await?;
    let before = server.seen().len();
    tokio::time::timeout(Duration::from_secs(60), run(&engine, "//pkg:slow"))
        .await
        .context("the lapse hung")??;

    let during = server.seen().split_off(before);
    assert!(
        during.iter().all(|s| s.method != "PUT"),
        "the upload skipped: {during:?}"
    );
    assert!(skips(&engine, CacheSkipReason::LapsedUnderLock) >= 1);
    assert_eq!(lines(&tool.ran), 1, "no command under the lock");
    assert_eq!(lines(&tool.built), 1, "no tool under the lock");
    assert_eq!(state(&engine), Some(CacheCredentialState::NotBootstrapped));
    Ok(())
}

/// A refresh that fails disables the cache once. The source runs one time for
/// all the operations that found the material lapsed, in this request and the
/// next, and they skip the cache as `disabled`. The socket's unit test of the
/// same name covers 100 helper calls.
#[tokio::test]
async fn a_failed_refresh_is_not_rerun_per_call() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    // Usable for 1.5-2s.
    let ran = write_expiring_credential(&ws, 4, "");
    let mut targets = vec![("t0", 0), ("next", 0)];
    let slow = ["s0", "s1", "s2", "s3", "s4", "s5"];
    targets.extend(slow.iter().map(|n| (*n, 3)));
    write_sleeping_targets(&ws, &targets);

    let (outs, log) = capture_warnings(async {
        run(&ws.engine, "//pkg:t0").await?;
        assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
        std::fs::write(ws.dir.path().join("fail"), "")?;
        let addrs: Vec<String> = slow.iter().map(|n| format!("//pkg:{n}")).collect();
        let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();
        run_together(&ws.engine, &addrs).await?;
        run(&ws.engine, "//pkg:next").await
    })
    .await;
    outs?;

    assert_eq!(lines(&ran), 2, "the first fetch, then one failed refresh");
    assert_eq!(log.matches(DISABLED).count(), 1, "one warning: {log}");
    match state(&ws.engine) {
        Some(CacheCredentialState::Disabled { phase, .. }) => assert_eq!(phase.as_str(), "refresh"),
        other => panic!("the cache is disabled: {other:?}"),
    }
    assert!(skips(&ws.engine, CacheSkipReason::Disabled) >= 1);
    assert!(unauthorized(&server.seen()).is_empty());
    Ok(())
}

/// After a failed first fetch, another process acquires the credential and
/// writes the store, as `heph auth login` does. The next root request fetches
/// from the store and enables the cache. The request that failed never fetches
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_clears_the_remembered_failure() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = write_expiring_credential(&ws, 3600, "");
    write_targets(&ws, &["t0", "t1", "t2", "t3", "t4"]);
    let fail = ws.dir.path().join("fail");
    std::fs::write(&fail, "")?;

    let failed = ws.engine.new_state();
    run_in(&ws.engine, &failed, "//pkg:t0").await?;
    run_in(&ws.engine, &failed, "//pkg:t1").await?;
    assert_eq!(lines(&ran), 1, "one failed fetch");
    assert!(matches!(
        state(&ws.engine),
        Some(CacheCredentialState::Disabled { .. })
    ));
    run(&ws.engine, "//pkg:t2").await?;
    assert_eq!(lines(&ran), 1, "nothing changed in the store: no fetch");

    // The sign-in, in another process.
    std::fs::remove_file(&fail)?;
    let login = ws.reopen()?;
    let addr = heph::htaddr::parse_addr(CREDENTIAL)?;
    login
        .acquire_credential(&login.new_state(), &addr, &Chain::root())
        .await?;
    assert_eq!(lines(&ran), 2, "the sign-in ran the source");

    run_in(&ws.engine, &failed, "//pkg:t3").await?;
    assert!(
        matches!(
            state(&ws.engine),
            Some(CacheCredentialState::Disabled { .. })
        ),
        "the failed request never fetches again"
    );
    common::drain(failed).await;

    run(&ws.engine, "//pkg:t4").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert_eq!(lines(&ran), 2, "the fetch was served by the store");
    let seen = server.seen();
    assert!(
        seen.iter().any(|s| s.method == "PUT"),
        "the enabled cache took the upload: {seen:?}"
    );
    assert!(unauthorized(&seen).is_empty(), "{seen:?}");
    Ok(())
}

/// A sign-in holds the credential lock. A lapse under a target's lock waits for
/// it at most `W`, which this test sets to 2s, then detaches and skips with
/// `credential_busy`. No command runs while the lock is held, and the cache
/// stays enabled. For a helper, see
/// `credential_refresh::a_helper_refresh_does_not_wait_on_a_login_holding_the_credential_lock`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_under_a_lock_does_not_wait_on_a_login_holding_the_credential_lock()
-> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    ws.engine
        .set_lapse_lock_wait_for_test(Duration::from_secs(2));
    // Usable for 1.5-2s.
    let ran = write_expiring_credential(&ws, 4, r#", timeout = "2s""#);
    write_sleeping_targets(&ws, &[("t0", 0), ("slow", 3)]);

    run(&ws.engine, "//pkg:t0").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    let addr = heph::htaddr::parse_addr(CREDENTIAL)?;
    let key = ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
        .await?
        .key;
    let login = CredentialLock::new(
        LockBackend::Fs,
        HomeDir::for_tests(ws.dir.path()).join("lock").join("auth"),
    );
    let held = login.write(&key).await?;
    // On a slow runner the 1.5-2s credential can lapse before the lock is
    // held, and the acquire above then refreshes it: count from here.
    let before = lines(&ran);

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(60), run(&ws.engine, "//pkg:slow"))
        .await
        .context("the refresh waited on the sign-in")??;
    let took = started.elapsed();
    // Counted while the lock is held: the refresh detached, so its flight runs
    // the source once the sign-in releases the lock.
    let ran_under_lock = lines(&ran);
    drop(held);

    assert!(skips(&ws.engine, CacheSkipReason::CredentialBusy) >= 1);
    assert!(
        took < Duration::from_secs(20),
        "bounded by W, well under the metadata timeout: {took:?}"
    );
    assert_eq!(ran_under_lock, before, "no command ran under the held lock");
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(unauthorized(&server.seen()).is_empty());
    Ok(())
}

/// The cache client is the only waiter of a refresh flight, and the source runs
/// longer than `W`. The client detaches at `W` and skips that operation as
/// `credential_busy`. The flight goes on: it runs its source to the end and
/// publishes, and the next operation finds the material with no new run.
///
/// The client must detach, not only stop waiting. A plain timeout around its
/// wait drops its attachment as a cancel, which kills the flight. Then nothing
/// is published, and every later operation runs the source again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cache_refresh_that_leaves_at_its_bound_detaches_and_the_flight_publishes()
-> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    ws.engine
        .set_lapse_lock_wait_for_test(Duration::from_secs(1));
    let root = ws.dir.path();
    let ran = root.join("cred-ran");
    let slow = root.join("slow");
    // Usable for 1.5-2s; once `slow` exists, a 3s run whose material lives
    // ten minutes.
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {ran}; if [ -e {slow} ]; then sleep 3; printf '{{\"token\":\"{TOKEN}\",\"exp\":600}}'; else printf '{{\"token\":\"{TOKEN}\",\"exp\":4}}'; fi"],
                                 fields = {{"token": "token"}}, expires = "exp")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran = ran.display(),
            slow = slow.display(),
        ),
    );
    write_sleeping_targets(&ws, &[("t0", 0), ("slow", 3), ("t1", 0)]);

    run(&ws.engine, "//pkg:t0").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert_eq!(lines(&ran), 1, "the first fetch");
    std::fs::write(&slow, "")?;

    // The material lapses while the target sleeps; its upload refreshes.
    run(&ws.engine, "//pkg:slow").await?;
    assert!(
        skips(&ws.engine, CacheSkipReason::CredentialBusy) >= 1,
        "the client left at W"
    );

    let deadline = Instant::now() + BOUND;
    while ws.engine.credential_flights_for_test() > 0 {
        assert!(Instant::now() < deadline, "the detached flight never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lines(&ran), 2, "the detached flight ran its source once");

    let busy = skips(&ws.engine, CacheSkipReason::CredentialBusy);
    run(&ws.engine, "//pkg:t1").await?;
    assert_eq!(
        lines(&ran),
        2,
        "the next operation found the published material: no new run"
    );
    assert_eq!(skips(&ws.engine, CacheSkipReason::CredentialBusy), busy);
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(unauthorized(&server.seen()).is_empty());
    Ok(())
}

/// A cache operation finds the credential's command already running in this
/// process: here a helper's refresh, which takes 3s. The operation waits at most
/// `W` (1s) over its whole refresh, then skips as `credential_busy`. The cache
/// stays enabled, and the command runs once.
/// `a_lapse_with_no_kept_sandbox_never_resolves_under_a_lock` covers a refresh
/// that has nothing to run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cache_refresh_skips_busy_after_its_bound_behind_an_in_process_command()
-> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    ws.engine
        .set_lapse_lock_wait_for_test(Duration::from_secs(1));
    // Usable for 1.5-2s.
    let ran = write_expiring_credential(&ws, 4, "");
    write_sleeping_targets(&ws, &[("t0", 0), ("t1", 0)]);

    run(&ws.engine, "//pkg:t0").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert_eq!(lines(&ran), 1, "the first fetch");
    std::fs::write(ws.dir.path().join("slow"), "")?;
    // The material lapses on the wall clock (the module's docs).
    tokio::time::sleep(Duration::from_millis(2_200)).await;

    let addr = heph::htaddr::parse_addr(CREDENTIAL)?;
    let helper = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        async move {
            engine
                .refresh_credential_source(&engine.new_state(), &addr, 0, &Chain::root())
                .await
        }
    });
    let deadline = Instant::now() + BOUND;
    while lines(&ran) < 2 {
        assert!(
            Instant::now() < deadline,
            "the helper's command never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    run(&ws.engine, "//pkg:t1").await?;
    assert!(
        skips(&ws.engine, CacheSkipReason::CredentialBusy) >= 1,
        "the operation left at W"
    );
    tokio::time::timeout(BOUND, helper)
        .await
        .context("the helper's refresh hung")???;
    assert_eq!(lines(&ran), 2, "the command ran once");
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(unauthorized(&server.seen()).is_empty());
    Ok(())
}

/// A requester cancelled during a slow first fetch leaves the cell as it found
/// it and remembers no failure, so the next request fetches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_fetch_leaves_the_cell_empty() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = write_expiring_credential(&ws, 3600, "");
    write_targets(&ws, &["t0", "t1"]);
    let slow = ws.dir.path().join("slow");
    std::fs::write(&slow, "")?;

    let rs = ws.engine.new_state();
    let requester = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        let rs = Arc::clone(&rs);
        async move { run_in(&engine, &rs, "//pkg:t0").await }
    });
    let deadline = Instant::now() + BOUND;
    while lines(&ran) == 0 {
        assert!(Instant::now() < deadline, "the fetch never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Fetching));
    rs.ctoken().cancel();
    let cancelled = tokio::time::timeout(BOUND, requester)
        .await
        .context("the cancelled requester hung")??;
    assert!(cancelled.is_err(), "the requester was cancelled");
    drop(rs);

    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped),
        "nothing remembered"
    );
    std::fs::remove_file(&slow)?;
    run(&ws.engine, "//pkg:t1").await?;
    assert_eq!(lines(&ran), 2, "the next request fetched");
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(unauthorized(&server.seen()).is_empty());
    Ok(())
}
