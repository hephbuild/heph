//! The helper socket's refresh (`refresh_credential_source`) is an acquire
//! from the source the host chose: it keys its material as the first acquire
//! did, a source's own credentials included, and gives material with no
//! expiry the declaration's `ttl`, as the first acquire does.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::engine::credential::Chain;
use heph::htaddr::parse_addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The credential.
const CRED: &str = "//auth:c";

/// The refresh, bounded: a hang is a failure with a name.
async fn refresh(ws: &Workspace) -> anyhow::Result<hplugin::credential::Material> {
    tokio::time::timeout(
        Duration::from_secs(60),
        ws.engine.refresh_credential_source(
            &ws.engine.new_state(),
            &parse_addr(CRED)?,
            0,
            &Chain::root(),
        ),
    )
    .await?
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
/// fetching joins that walk's command flight and answers with what it
/// stored: one source run per resolution key in the process, never a second
/// run beside the first.
///
/// The source reports no expiry and the declaration no `ttl`, so nothing
/// reaches the store. A bounded one would be deduplicated anyway by the
/// cross-process lock's store re-check, and the test could not tell the
/// joined flight from it.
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
        let walk = tokio::spawn({
            let engine = ws.engine.clone();
            let addr = addr.clone();
            async move {
                engine
                    .acquire_credential(&engine.new_state(), &addr, &Chain::root())
                    .await
            }
        });
        // The walk's flight is Running once its source has started.
        while !counter.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refreshed = refresh(&ws).await?;
        let walked = walk.await??;
        assert_eq!(
            (
                walked.material.fields["token"].as_str(),
                refreshed.fields["token"].as_str()
            ),
            ("t1", "t1"),
            "the refresh waits for the walk in flight and answers with its material"
        );
        anyhow::Ok(())
    })
    .await??;
    assert_eq!(
        std::fs::read_to_string(&counter)?.lines().count(),
        1,
        "the source ran once"
    );
    Ok(())
}
