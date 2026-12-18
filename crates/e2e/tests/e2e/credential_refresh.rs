//! The helper socket's refresh (a live credential's `current`, over the
//! lapsed material a run holds) is an acquire from the source the host
//! chose: it keys its material as the first acquire did, a source's own
//! credentials included, and gives material with no expiry the
//! declaration's `ttl`, as the first acquire does. It runs under the
//! consumer's lock, so it never builds a tool and waits on a sign-in's
//! credential lock only up to D33's bound.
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

/// Material this engine never acquired, long lapsed, from source 0: what a
/// helper's socket holds once it lapsed, under a key no cell or store entry
/// has, so the refresh re-runs the source rather than adopting the first
/// acquire's material from the cell or the store under its own key (the
/// source's re-run still keys what it brings as the first acquire did).
pub(crate) fn never_acquired() -> Acquired {
    Acquired {
        env_derived: false,
        memory_only: false,
        material: hplugin::credential::Material {
            expires_at: Some(1),
            ..Default::default()
        },
        source: "never".to_string(),
        source_index: 0,
        acquired_at: UNIX_EPOCH,
        key: "never-acquired".to_string(),
        from_disk: false,
        derived_from: Vec::new().into(),
    }
}

/// The refresh a helper call makes over `held` on `engine`, bounded: a hang
/// is a failure with a name.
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

/// A source reporting no expiry, refreshed, still gets the declared `ttl`:
/// without it the refreshed material would be unbounded, never stored, and
/// served past the lifetime the author declared.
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
/// before the credential's: the acquire and a helper refresh both give it
/// the source's 45 minutes, not the credential's 10.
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

/// A credential whose source needs another credential: its key folds the
/// inner credential's key in. A refresh writes under the key the first
/// acquire used, so the next acquire finds it, and no second entry is left
/// under a key nothing reads.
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
    // The entry lapsed, on disk and in the cell, as it has when the socket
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

/// A refresh that arrives while a chain walk of the same credential is
/// fetching waits for that walk and answers with what it stored: one fetch
/// per credential in the process, never a second run of the source beside
/// the first.
///
/// The source reports no expiry and the declaration no `ttl`, so nothing
/// reaches the store. A bounded one would be deduplicated anyway by the
/// cross-process lock's store re-check, and the test could not tell the
/// cell's lock from it.
///
/// The refresh holds lapsed material under the key the walk acquires under,
/// as a run's helper does: a first walk tells the key, and the cell is then
/// emptied so the second walk runs the source again.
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
        // The walk holds the cell's fetch lock once its source has started.
        while lines(&counter) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let held = Acquired {
            key: first.key.clone(),
            ..never_acquired()
        };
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

/// The converse of `a_helper_refresh_waits_for_a_walk_in_flight`: a chain
/// walk that arrives while a helper's refresh of the same credential runs its
/// source joins that refresh and answers with what it published, rather than
/// run the source a second time beside it (one fetch per credential in the
/// process). The refresh does not hold the cell's fetch lock while its source
/// runs (holders under another key must not queue behind it), so this is the
/// walk joining the refresh in flight, not waiting on a lock.
///
/// No expiry and no `ttl`, as in the converse: nothing reaches the store, so
/// the cross-process lock's store re-check cannot be what deduplicates.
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
            let held = Acquired {
                key: first.key.clone(),
                ..never_acquired()
            };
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

/// D33, the helper half of `a_lapse_with_no_kept_sandbox_never_resolves_under_a_lock`:
/// a source with tools whose first fetch kept no sandbox in this engine (its
/// material came from the store, or was never fetched here) is not refreshed:
/// the refresh fails naming the credential, and nothing builds or runs, since
/// a refresh runs under the target's lock (the helper exits 1 with it).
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

/// D33, the helper half of
/// `a_refresh_under_a_lock_does_not_wait_on_a_login_holding_the_credential_lock`:
/// a sign-in holds the cross-process credential lock; a helper refresh waits
/// for it at most the source's `timeout` (here 2s, under D25's 20s), then
/// fails naming the credential, and the source never runs.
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
    // The entry lapsed, on disk and in the cell, as it has when the socket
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
    drop(held);

    let msg = format!("{err:#}");
    assert!(msg.contains(CRED), "names the credential: {msg}");
    assert!(
        err.chain().any(|e| e.is::<CredentialLockBusy>()),
        "a typed busy: {msg}"
    );
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(20),
        "bounded by the source's timeout, under D25's bound: {took:?}"
    );
    assert_eq!(lines(&ran), 1, "the source never ran under the held lock");
    Ok(())
}

/// One clock (RA-F1, FQ9): an acquire reads material's age off the
/// engine's wall clock, the one a refresh's timer reads, both in the cell
/// and in the store. Material whose `ttl` lapsed on that clock is fetched
/// again, though the system clock says it is still good.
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
