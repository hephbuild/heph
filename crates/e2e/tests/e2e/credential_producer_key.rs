//! A producer-sourced credential's store key folds in the producer's
//! definition hash and what its hashed inputs hold: editing the producer's
//! definition re-fetches, and so does a file it reads changing (unlike an
//! `exec` source's files, `docs/CREDENTIALS.md`).
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, run_drain};
use heph::engine::Engine;
use heph::engine::credential::{Acquired, Chain};
use heph::htaddr::parse_addr;
use std::sync::Arc;
use std::time::Duration;

const CRED: &str = "//auth:c";
const USE: &str = "//app:use";

/// `//auth:fetch` mints `<role>:<contents of role.txt>`; `//auth:c` keeps it
/// for an hour, so a second process is served it from the store.
fn auth_build(role: &str) -> String {
    format!(
        r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       deps = [file("role.txt")],
       run = "printf '{{\"token\":\"%s:%s\"}}' {role} \"$(cat role.txt)\" > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "1h",
       present = {{"env": {{"T": "${{token}}"}}}})
"#
    )
}

/// A fresh process's acquisition of [`CRED`], then what [`USE`] was presented.
async fn acquire_and_use(engine: &Arc<Engine>) -> anyhow::Result<(Acquired, String)> {
    let got = tokio::time::timeout(
        Duration::from_secs(60),
        engine.acquire_credential(&engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
    )
    .await??;
    let used = tokio::time::timeout(Duration::from_secs(60), run_drain(engine, USE)).await?;
    Ok((got, used))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn editing_the_producer_definition_refetches_and_a_file_it_reads_does_not()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("auth/role.txt", "one");
    ws.write_build_file("auth", &auth_build("reader"));
    ws.write_build_file(
        "app",
        r#"target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = "printf '%s' \"$T\" > o.txt")"#,
    );

    let (first, used) = acquire_and_use(&ws.engine).await?;
    assert!(!first.from_disk, "the first acquisition runs the producer");
    assert_eq!(first.material.fields["token"], "reader:one");
    assert_eq!(used, "reader:one");

    // The producer's definition changes: another role. A new process must run
    // it again rather than serve the stored `reader` material.
    ws.write_build_file("auth", &auth_build("admin"));
    let (second, used) = acquire_and_use(&ws.reopen()?).await?;
    assert!(
        !second.from_disk,
        "an edited producer definition must not be served the old entry"
    );
    assert_ne!(second.key, first.key, "the definition is in the store key");
    assert_eq!(second.material.fields["token"], "admin:one");
    assert_eq!(used, "admin:one");

    // A file the producer reads changes, its definition does not: what its
    // hashed inputs hold is in the key too (`producer-inputs:<digest>`), so
    // the producer runs again rather than serving the old file's material.
    ws.write_file("auth/role.txt", "two");
    let (third, used) = acquire_and_use(&ws.reopen()?).await?;
    assert!(!third.from_disk, "a file the producer reads is keyed");
    assert_ne!(third.key, second.key);
    assert_eq!(third.material.fields["token"], "admin:two");
    assert_eq!(used, "admin:two");
    Ok(())
}
