//! The credential store's sweep through the engine. The first acquisition an
//! engine makes from the disk tier starts the sweep, and the build does not
//! wait for it. The sweep removes what no process can serve: an expired entry
//! that nothing will ask for again, and files that no entry reaches. The entry
//! that the acquisition wrote stays.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::engine::CredentialStore;
use heph::engine::credential::Chain;
use heph::htaddr::parse_addr;
use hplugin::credential::Material;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CRED: &str = "//auth:c";

/// Polls `cond` until it holds, for at most 30s: the sweep runs in a task the
/// acquisition does not await.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_acquisition_sweeps_what_no_process_can_serve() -> anyhow::Result<()> {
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
    let store = CredentialStore::new(&ws.engine.home);
    // An entry, with its files, under a key that no chain produces any more.
    // It was acquired two hours ago and expired one hour ago.
    let now = SystemTime::now();
    let acquired = now - Duration::from_secs(7200);
    let lapsed = Material {
        fields: BTreeMap::from([("token".to_string(), "old".to_string())]),
        files: BTreeMap::new(),
        expires_at: Some(acquired.duration_since(UNIX_EPOCH)?.as_secs() + 3600),
        ..Material::default()
    };
    let orphan = "00000000000000aa";
    assert!(store.put(orphan, "//auth:gone", "exec(x)", &[], &lapsed, acquired)?);
    std::fs::create_dir_all(store.files_dir(orphan))?;
    // Files whose entry is gone.
    let stray = store.files_dir("00000000000000bb");
    std::fs::create_dir_all(&stray)?;
    let orphan_entry = store.root().join(format!("{orphan}.json"));

    let got = tokio::time::timeout(
        Duration::from_secs(60),
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
    )
    .await??;

    eventually("the sweep", || {
        !orphan_entry.exists() && !store.files_dir(orphan).exists() && !stray.exists()
    })
    .await;
    assert!(
        store.get(&got.key, SystemTime::now()).is_some(),
        "the entry this acquisition wrote is kept"
    );
    Ok(())
}
