//! The helper socket's refresh is a live credential's `current`, over the
//! lapsed material that a run holds. It is an acquire from the source the host
//! chose. It keys its material as the first acquire did, a source's own
//! credentials included. It gives material with no expiry the declaration's
//! `ttl`, as the first acquire does.
//!
//! It runs under the consumer's lock, so it never builds a tool. For the same
//! reason it waits only a bounded time for a credential lock that a sign-in
//! holds.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::engine::credential::{Acquired, Chain, CredentialLock, CredentialLockBusy};
use heph::engine::{Engine, LockBackend};
use heph::htaddr::parse_addr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The credential.
const CRED: &str = "//auth:c";

/// Material from source 0 that this engine never acquired and that lapsed long
/// ago, as a helper's socket holds it.
///
/// No cell or store entry has its key. So the refresh re-runs the source, and
/// does not adopt the first acquire's material from the cell or the store. The
/// re-run still keys its material as the first acquire did.
pub(crate) fn never_acquired() -> Acquired {
    Acquired::outside_fetch(
        hplugin::credential::Material {
            expires_at: Some(1),
            ..Default::default()
        },
        "never",
        "never-acquired".to_string(),
    )
}

/// The refresh a helper call makes over `held` on `engine`. It has a time
/// limit, so a hang fails the test.
pub(crate) async fn refresh_held(
    engine: &Arc<Engine>,
    addr: &str,
    held: Acquired,
) -> anyhow::Result<hplugin::credential::Material> {
    let live = engine
        .live_credential(&engine.new_state(), &parse_addr(addr)?, held)
        .await?;
    tokio::time::timeout(Duration::from_secs(60), live.current()).await?
}

/// The refresh over material this engine never acquired.
async fn refresh(ws: &Workspace) -> anyhow::Result<hplugin::credential::Material> {
    refresh_held(&ws.engine, CRED, never_acquired()).await
}

/// Every store entry, as `(key, addr, token)`.
fn store_entries(ws: &Workspace) -> anyhow::Result<Vec<(String, String, String)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(ws.engine.home.join("auth"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let key = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let text = |pointer: &str| {
            v.pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        out.push((key, text("/addr"), text("/material/fields/token")));
    }
    out.sort();
    Ok(out)
}

/// Refreshed material that reports no expiry still gets the declared `ttl`.
/// Without it the material would be unbounded, never stored, and served past
/// the lifetime that the author declared.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_keeps_the_declared_ttl() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"t\"}'"],
                                 fields = {"token": "token"})],
       ttl = "10m",
       present = {"env": {"T": "${token}"}})
"#,
    );
    let before = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let material = refresh(&ws).await?;
    let after = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let Some(expires_at) = material.expires_at else {
        panic!(
            "a refresh dropped the declared ttl: {:?}",
            material.expires_at
        );
    };
    assert!(
        (before + 600..=after + 600).contains(&expires_at),
        "expires_at {expires_at} is not ttl after the refresh ({before}..={after})"
    );
    Ok(())
}

/// A source's own `ttl` bounds material that reports no expiry, and comes
/// before the credential's. The acquire and a helper refresh both give the
/// material the source's 45 minutes, not the credential's 10.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_ttl_fills_in_for_material_with_no_expiry() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf raw-tok"], kind = "bearer", ttl = "45m")],
       ttl = "10m",
       present = {"env": {"T": "${token}"}})
"#,
    );
    let before = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let acquired = tokio::time::timeout(
        Duration::from_secs(60),
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
    )
    .await??;
    let refreshed = refresh(&ws).await?;
    let after = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    for (what, material) in [("acquire", acquired.material), ("refresh", refreshed)] {
        assert_eq!(
            material.fields.get("token").map(String::as_str),
            Some("raw-tok"),
            "{what}"
        );
        let expires_at = material.expires_at.unwrap_or_default();
        assert!(
            (before + 2700..=after + 2700).contains(&expires_at),
            "{what}: expires_at {expires_at} is not the source's ttl ({before}..={after})"
        );
    }
    Ok(())
}

/// When a credential's source needs another credential, the key of the first
/// holds the key of the second. A refresh writes under the key the first
/// acquire used, so the next acquire finds it. No second entry is left under a
/// key that nothing reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_stores_under_the_acquire_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("acquisitions");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "inner", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"inner\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"INNER": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo >> {counter}; n=0; while read -r l; do n=$((n+1)); done < {counter}; printf '{{\"token\":\"t%s\"}}' $n"],
                                 fields = {{"token": "token"}},
                                 credentials = ["//auth:inner"])],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            counter = counter.display()
        ),
    );
    let first = ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &parse_addr(CRED)?, &Chain::root())
        .await?;
    assert_eq!(first.material.fields["token"], "t1");
    // The entry lapses, on disk and in the cell, as it has when the socket
    // refreshes.
    std::fs::remove_file(
        ws.engine
            .home
            .join("auth")
            .join(format!("{}.json", first.key)),
    )?;
    ws.engine.forget_credentials();

    let refreshed = refresh(&ws).await?;
    assert_eq!(refreshed.fields["token"], "t2");
    let mine: Vec<_> = store_entries(&ws)?
        .into_iter()
        .filter(|(_, addr, _)| addr == CRED)
        .map(|(key, _, token)| (key, token))
        .collect();
    assert_eq!(
        mine,
        vec![(first.key.clone(), "t2".to_string())],
        "the refresh is stored under the first acquire's key, and only there"
    );
    Ok(())
}

/// A refresh can arrive while a chain walk of the same credential fetches. It
/// joins that walk's command flight and answers with what the walk stored. So
/// the process has one source run per resolution key, never two at once.
///
/// The source reports no expiry and the declaration has no `ttl`, so nothing
/// reaches the store. With an expiry, the store re-check under the
/// cross-process lock would also prevent the second run. The test could not
/// tell that from a joined flight.
///
/// The refresh holds lapsed material under the key the walk acquires under,
/// as a run's helper does. A first walk gives the key. The test then empties
/// the cell, so the second walk runs the source again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_waits_for_a_walk_in_flight() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("acquisitions");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo >> {counter}; n=0; while read -r l; do n=$((n+1)); done < {counter}; sleep 1; printf '{{\"token\":\"t%s\"}}' $n"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            counter = counter.display()
        ),
    );
    let addr = parse_addr(CRED)?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let first = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
            .await?;
        assert_eq!(first.material.fields["token"], "t1");
        ws.engine.forget_credentials();
        let walk = tokio::spawn({
            let engine = ws.engine.clone();
            let addr = addr.clone();
            async move {
                engine
                    .acquire_credential(&engine.new_state(), &addr, &Chain::root())
                    .await
            }
        });
        // The walk's flight is `Running` once its source has started.
        while lines(&counter) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut held = never_acquired();
        held.key = first.key.clone();
        let refreshed = refresh_held(&ws.engine, CRED, held).await?;
        let walked = walk.await??;
        assert_eq!(
            (
                walked.material.fields["token"].as_str(),
                refreshed.fields["token"].as_str()
            ),
            ("t2", "t2"),
            "the refresh waits for the walk in flight and answers with its material"
        );
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(
        lines(&counter),
        2,
        "the source ran once per walk, never for the refresh"
    );
    Ok(())
}

/// The converse of `a_helper_refresh_waits_for_a_walk_in_flight`. A chain walk
/// can arrive while a helper's refresh of the same credential runs its source.
/// The walk joins that refresh and answers with what it published. It does not
/// run the source a second time, so the process has one fetch per credential.
///
/// The refresh does not hold the cell's fetch lock while its source runs,
/// because holders under another key must not queue behind it. So the walk
/// joins the refresh in flight and does not wait on a lock.
///
/// There is no expiry and no `ttl`, as in the converse. Nothing reaches the
/// store, so the store re-check under the cross-process lock cannot be what
/// prevents the second run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_walk_joins_a_helper_refresh_in_flight() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("acquisitions");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo >> {counter}; n=0; while read -r l; do n=$((n+1)); done < {counter}; sleep 1; printf '{{\"token\":\"t%s\"}}' $n"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            counter = counter.display()
        ),
    );
    let addr = parse_addr(CRED)?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let first = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
            .await?;
        assert_eq!(first.material.fields["token"], "t1");
        ws.engine.forget_credentials();
        let refresh = tokio::spawn({
            let engine = ws.engine.clone();
            let mut held = never_acquired();
            held.key = first.key.clone();
            async move { refresh_held(&engine, CRED, held).await }
        });
        // The refresh's source has started: it is in flight.
        while lines(&counter) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let walked = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
            .await?;
        let refreshed = refresh.await??;
        assert_eq!(
            (
                walked.material.fields["token"].as_str(),
                refreshed.fields["token"].as_str()
            ),
            ("t2", "t2"),
            "the walk joins the refresh in flight and answers with its material"
        );
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(
        lines(&counter),
        2,
        "the source ran once for the first walk and once for the refresh, never for the second walk"
    );
    Ok(())
}

/// The lines in `path`, 0 when it does not exist.
fn lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// The first fetch of a source with tools may have kept no sandbox in this
/// engine: its material came from the store, or was never fetched here. Such a
/// source is not refreshed. The refresh fails and names the credential, and
/// the helper exits 1. Nothing builds or runs, since a refresh runs under the
/// target's lock. `a_lapse_with_no_kept_sandbox_never_resolves_under_a_lock`
/// covers the same rule without a helper.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_with_no_kept_sandbox_fails_naming_the_credential() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let built = ws.dir.path().join("tool-built");
    let ran = ws.dir.path().join("cli-ran");
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{}'\nprintf '{{\"token\":\"t\"}}'\n",
            ran.display()
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "heph-e2e-refresh-cli",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "echo x >> {}; cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built.display()
        ),
    );
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["heph-e2e-refresh-cli"], fields = {"token": "token"},
                                 tools = ["//tools:cli"])],
       ttl = "10m",
       present = {"env": {"T": "${token}"}})
"#,
    );

    let err = refresh(&ws)
        .await
        .expect_err("no kept sandbox: nothing to re-run in");
    let msg = format!("{err:#}");
    assert!(msg.contains(CRED), "names the credential: {msg}");
    assert!(msg.contains("no fetch sandbox"), "says why: {msg}");
    assert_eq!(lines(&built), 0, "no tool builds under the lock");
    assert_eq!(lines(&ran), 0, "no command runs");
    Ok(())
}

/// While a sign-in holds the cross-process credential lock, a helper refresh
/// waits for it at most `min(W, the source's timeout)`. `W` is the engine's
/// bound on that wait, 20s by default, and the timeout here is 2s. The refresh
/// then detaches and fails, naming the credential. The source never runs under
/// the held lock.
/// `a_refresh_under_a_lock_does_not_wait_on_a_login_holding_the_credential_lock`
/// covers the same rule without a helper.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_does_not_wait_on_a_login_holding_the_credential_lock()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("cred-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {}; printf '{{\"token\":\"t\"}}'"],
                                 fields = {{"token": "token"}}, timeout = "2s")],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran.display()
        ),
    );
    let first = ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &parse_addr(CRED)?, &Chain::root())
        .await?;
    assert_eq!(lines(&ran), 1);
    // The entry lapses, on disk and in the cell, as it has when the socket
    // refreshes.
    std::fs::remove_file(
        ws.engine
            .home
            .join("auth")
            .join(format!("{}.json", first.key)),
    )?;
    ws.engine.forget_credentials();
    let login = CredentialLock::new(LockBackend::Fs, ws.engine.home.join("lock").join("auth"));
    let held = login.write(&first.key).await?;

    let started = Instant::now();
    let err = refresh(&ws)
        .await
        .expect_err("the sign-in holds the lock past the bound");
    let took = started.elapsed();
    // Counted under the lock: the refresh detached, so its flight runs the
    // source once the sign-in releases the lock.
    let ran_under_lock = lines(&ran);
    drop(held);

    let msg = format!("{err:#}");
    assert!(msg.contains(CRED), "names the credential: {msg}");
    assert!(
        err.chain().any(|e| e.is::<CredentialLockBusy>()),
        "a typed busy: {msg}"
    );
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(20),
        "bounded by the source's timeout, not by the engine's 20s: {took:?}"
    );
    assert_eq!(
        ran_under_lock, 1,
        "the source never ran under the held lock"
    );
    Ok(())
}

/// How long a refresh waits for another process's credential lock in the tests
/// below, set with `set_lapse_lock_wait_for_test`. The default is 20s.
const W: Duration = Duration::from_millis(500);

/// `//auth:c`, whose source appends a line to `ran`, then, when `gate` is
/// given, waits for that file to exist, then prints the token `t`.
fn write_counting(ws: &Workspace, ran: &std::path::Path, gate: Option<&std::path::Path>) {
    let wait = gate.map_or_else(String::new, |g| {
        format!("while [ ! -e {} ]; do sleep 0.02; done; ", g.display())
    });
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {ran}; {wait}printf '{{\"token\":\"t\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran = ran.display(),
        ),
    );
}

/// Acquires `//auth:c`, then makes it lapse, on disk and in the cell, as it
/// has when the socket refreshes. Then takes its lock as another process
/// would: the lock has its own file description, so `flock(2)` excludes the
/// engine.
async fn lapsed_under_another_process(
    ws: &Workspace,
) -> anyhow::Result<Box<dyn std::any::Any + Send>> {
    let first = ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &parse_addr(CRED)?, &Chain::root())
        .await?;
    std::fs::remove_file(
        ws.engine
            .home
            .join("auth")
            .join(format!("{}.json", first.key)),
    )?;
    ws.engine.forget_credentials();
    let login = CredentialLock::new(LockBackend::Fs, ws.engine.home.join("lock").join("auth"));
    login.write(&first.key).await
}

/// Polls until no credential flight is left.
async fn until_no_flight(ws: &Workspace) {
    while ws.engine.credential_flights_for_test() > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A helper refresh that finds the credential's command running in this
/// process waits for it with no time limit. The command takes 2s, [`W`] is
/// 500ms, and the refresh gets the command's material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_waits_for_a_slow_in_process_command() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.engine.set_lapse_lock_wait_for_test(W);
    let ran = ws.dir.path().join("cred-ran");
    let gate = ws.dir.path().join("gate");
    write_counting(&ws, &ran, Some(&gate));
    let addr = parse_addr(CRED)?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let fetch = tokio::spawn({
            let engine = ws.engine.clone();
            let addr = addr.clone();
            async move {
                engine
                    .acquire_credential(&engine.new_state(), &addr, &Chain::root())
                    .await
            }
        });
        while lines(&ran) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refresh = tokio::spawn({
            let ws_engine = ws.engine.clone();
            let addr = addr.clone();
            async move {
                ws_engine
                    .refresh_credential_source(&ws_engine.new_state(), &addr, 0, &Chain::root())
                    .await
            }
        });
        // The command runs past the bound: 4 × W.
        tokio::time::sleep(4 * W).await;
        assert!(!refresh.is_finished(), "the refresh still waits");
        std::fs::write(&gate, "")?;
        let refreshed = refresh.await??;
        assert_eq!(refreshed.fields["token"], "t", "the command's material");
        fetch.await??;
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(lines(&ran), 1, "the command ran once");
    Ok(())
}

/// A refresh is busy only while another process holds the credential's lock.
/// - (a) Another process holds it. The flight is `AwaitingOtherProcess`, and
///   the refresh fails at [`W`] with a typed busy, which is not remembered.
/// - (c) The lock is released. The detached flight takes it, runs once and
///   publishes. The next refresh is a cell hit.
/// - (b) The engine's own flight waits in its command. The phase is
///   `Running`, never `AwaitingOtherProcess`, and the refresh waits past
///   [`W`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_is_busy_only_while_another_process_holds_the_flock() -> anyhow::Result<()> {
    use heph::engine::credential_flight::Phase;
    let addr = parse_addr(CRED)?;

    // (a)
    let ws = Workspace::new();
    ws.engine.set_lapse_lock_wait_for_test(W);
    let ran = ws.dir.path().join("cred-ran");
    write_counting(&ws, &ran, None);
    let held = lapsed_under_another_process(&ws).await?;
    let started = Instant::now();
    let pending = tokio::spawn({
        let ws_engine = ws.engine.clone();
        let addr = addr.clone();
        async move {
            ws_engine
                .refresh_credential_source(&ws_engine.new_state(), &addr, 0, &Chain::root())
                .await
        }
    });
    while ws.engine.credential_phase_for_test(&addr) != Some(Phase::AwaitingOtherProcess) {
        assert!(!pending.is_finished(), "the refresh ended before it waited");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let err = tokio::time::timeout(Duration::from_secs(60), pending)
        .await??
        .expect_err("busy at W");
    let took = started.elapsed();
    assert!(
        hcore::hmemoizer::find::<CredentialLockBusy>(&err).is_some(),
        "(a) a typed busy: {err:#}"
    );
    assert!(
        hcore::hmemoizer::find::<heph::engine::credential::AcquireFailed>(&err)
            .is_none_or(|f| !f.remember),
        "(a) not remembered: {err:#}"
    );
    assert!(
        took >= W && took < Duration::from_secs(20),
        "(a) bounded by W: {took:?}"
    );
    assert_eq!(lines(&ran), 1, "(a) nothing ran under the held lock");

    // (c)
    drop(held);
    tokio::time::timeout(Duration::from_secs(60), until_no_flight(&ws)).await?;
    assert_eq!(lines(&ran), 2, "(c) the detached flight ran once");
    let hit = refresh(&ws).await?;
    assert_eq!(hit.fields["token"], "t");
    assert_eq!(lines(&ran), 2, "(c) the next refresh is a cell hit");

    // (b)
    let ws = Workspace::new();
    ws.engine.set_lapse_lock_wait_for_test(W);
    let ran = ws.dir.path().join("cred-ran");
    let gate = ws.dir.path().join("gate");
    write_counting(&ws, &ran, Some(&gate));
    let fetch = tokio::spawn({
        let engine = ws.engine.clone();
        let addr = addr.clone();
        async move {
            engine
                .acquire_credential(&engine.new_state(), &addr, &Chain::root())
                .await
        }
    });
    while lines(&ran) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pending = tokio::spawn({
        let ws_engine = ws.engine.clone();
        let addr = addr.clone();
        async move {
            ws_engine
                .refresh_credential_source(&ws_engine.new_state(), &addr, 0, &Chain::root())
                .await
        }
    });
    // Deliberately past the bound: a bounded wait would have ended.
    tokio::time::sleep(4 * W).await;
    assert!(!pending.is_finished(), "(b) the refresh waits past W");
    assert_eq!(
        ws.engine.credential_phase_for_test(&addr),
        Some(Phase::Running),
        "(b) the engine's own flight runs its command"
    );
    std::fs::write(&gate, "")?;
    let got = tokio::time::timeout(Duration::from_secs(60), pending).await???;
    assert_eq!(got.fields["token"], "t");
    tokio::time::timeout(Duration::from_secs(60), fetch).await???;
    assert_eq!(lines(&ran), 1, "(b) one run");
    Ok(())
}

/// A helper refresh is cancelled while its flight waits for another process's
/// lock. It is the only waiter, so its cancellation ends the flight, and no
/// failure is remembered. Once the lock is free, the next refresh runs the
/// command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_in_awaiting_other_process_remembers_nothing() -> anyhow::Result<()> {
    use heph::engine::credential_flight::Phase;
    let addr = parse_addr(CRED)?;
    let ws = Workspace::new();
    let ran = ws.dir.path().join("cred-ran");
    write_counting(&ws, &ran, None);
    let held = lapsed_under_another_process(&ws).await?;
    let rs = ws.engine.new_state();
    let pending = tokio::spawn({
        let ws_engine = ws.engine.clone();
        let (rs, addr) = (rs.clone(), addr.clone());
        async move {
            ws_engine
                .refresh_credential_source(&rs, &addr, 0, &Chain::root())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(60), async {
        while ws.engine.credential_phase_for_test(&addr) != Some(Phase::AwaitingOtherProcess) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    rs.ctoken().cancel();
    let err = tokio::time::timeout(Duration::from_secs(60), pending)
        .await??
        .expect_err("cancelled");
    assert!(
        hcore::hmemoizer::find::<heph::engine::credential::AcquireFailed>(&err)
            .is_none_or(|f| !f.remember),
        "not remembered: {err:#}"
    );
    tokio::time::timeout(Duration::from_secs(60), until_no_flight(&ws)).await?;
    drop(held);
    let got = refresh(&ws).await?;
    assert_eq!(got.fields["token"], "t");
    assert_eq!(lines(&ran), 2, "the next refresh ran the command");
    Ok(())
}

/// An acquire reads the age of material from the engine's wall clock, in the
/// cell and in the store. The timer of a refresh reads the same clock.
/// Material whose `ttl` lapsed on that clock is fetched again, though the
/// system clock says it is still good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acquire_ages_material_on_the_engines_wall_clock() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("cred-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {}; printf '{{\"token\":\"t\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran.display()
        ),
    );
    let addr = parse_addr(CRED)?;
    let acquire = async || {
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
            .await
    };
    let first = acquire().await?;
    let again = acquire().await?;
    assert_eq!(again.key, first.key);
    assert_eq!(lines(&ran), 1, "held, the cell serves it");

    ws.engine.advance_wall_clock(Duration::from_secs(11 * 60));
    let lapsed = acquire().await?;
    assert_eq!(lines(&ran), 2, "lapsed on the wall clock: the source ran");
    assert!(!lapsed.from_disk, "not the lapsed store entry");
    assert!(
        lapsed.acquired_at >= first.acquired_at + Duration::from_secs(11 * 60),
        "stamped on the wall clock: {:?} after {:?}",
        lapsed.acquired_at,
        first.acquired_at
    );
    Ok(())
}
