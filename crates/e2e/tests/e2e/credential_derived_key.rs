//! What `heph auth status` and `explain` read for a credential whose source
//! names another credential: the entry a run filed under the key that folds
//! in the parent's, found without acquiring the parent.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, run_drain};
use heph::engine::Engine;
use heph::engine::credential::{StoreLookup, parse_for_fetch};
use heph::htaddr::{Addr, parse_addr};
use std::sync::Arc;
use std::time::Duration;

const CHILD: &str = "//auth:child";
const CONTROL: &str = "//auth:control";

/// `//auth:parent`, a passthrough of `parent_file` (never stored: it has no
/// expiry); `//auth:child`, an `exec` source naming it, kept for an hour, so
/// its entry is keyed on the parent's key; `//auth:control`, the same with
/// no parent.
fn auth_build(parent_file: &str) -> String {
    format!(
        r#"
target(name = "parent", driver = "auth.credential",
       sources = [heph.auth.passthrough(paths = {{"p": "{parent_file}"}})],
       present = {{"env": {{"PARENT_FILE": "${{file:p}}"}}}})
target(name = "child", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo child-$$"], credentials = [":parent"], ttl = "1h")],
       present = {{"env": {{"CHILD": "${{value}}"}}}})
target(name = "control", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo control-$$"], ttl = "1h")],
       present = {{"env": {{"CONTROL": "${{value}}"}}}})
"#
    )
}

fn workspace() -> Workspace {
    let ws = Workspace::new();
    ws.write_file("secrets/parent.txt", "x");
    ws.write_file("secrets/other.txt", "y");
    let parent = ws.dir.path().join("secrets/parent.txt");
    ws.write_build_file("auth", &auth_build(&parent.display().to_string()));
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:child"], run = 'test -n "$CHILD" && echo ok > o.txt')
target(name = "use_control", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:control"], run = 'test -n "$CONTROL" && echo ok > o.txt')
"#,
    );
    ws
}

/// The store entry `engine` reads for `addr`'s first source, as `heph auth
/// status` and `explain` look it up.
async fn stored(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<StoreLookup> {
    let addr: Addr = parse_addr(addr)?;
    let rs = engine.new_state();
    let spec = Arc::clone(engine).get_spec(rs.clone(), &addr).await?;
    let def = parse_for_fetch(&spec)?;
    let source = def.sources.first().expect("one source");
    engine.stored_hit(&rs, &addr, source).await
}

/// The repro: a run files `//auth:child`'s material under a key that folds
/// in `//auth:parent`'s, and another process finds that entry, as it finds
/// `//auth:control`'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_derived_credentials_entry_is_found_without_acquiring_its_parent() -> anyhow::Result<()> {
    let ws = workspace();
    for addr in ["//app:use", "//app:use_control"] {
        let out =
            tokio::time::timeout(Duration::from_secs(60), run_drain(&ws.engine, addr)).await?;
        assert_eq!(out.trim(), "ok", "{addr}");
    }

    let engine = ws.reopen()?;
    let control = stored(&engine, CONTROL).await?;
    assert!(
        matches!(control, StoreLookup::Hit(_)),
        "the control is found, as before: {control:?}"
    );
    let StoreLookup::Hit(child) = stored(&engine, CHILD).await? else {
        panic!("the derived entry is found");
    };
    assert_eq!(child.derived_from, vec!["//auth:parent".to_owned()]);
    assert!(child.material.expires_at.is_some(), "kept for an hour");

    // The parent's declaration changes, so its key does, and the child's: a
    // run would acquire again, and the old entry is not reported as the one
    // it would use. The store still holds it, so the lookup says the key
    // depends on the parent rather than that nothing is held.
    let other = ws.dir.path().join("secrets/other.txt");
    ws.write_build_file("auth", &auth_build(&other.display().to_string()));
    let engine = ws.reopen()?;
    let found = stored(&engine, CHILD).await?;
    let StoreLookup::DependsOn { parents } = &found else {
        panic!("a stale entry is not what a run would use: {found:?}");
    };
    assert_eq!(parents, &vec![parse_addr("//auth:parent")?]);
    Ok(())
}

/// A source naming a credential `persist = False` keeps nothing on disk: the
/// lookup finds nothing, whatever the store holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_derived_from_a_memory_only_one_is_never_found() -> anyhow::Result<()> {
    let ws = workspace();
    run_drain(&ws.engine, "//app:use").await;
    let parent = ws.dir.path().join("secrets/parent.txt");
    let build = auth_build(&parent.display().to_string()).replacen(
        r#"driver = "auth.credential","#,
        r#"driver = "auth.credential", persist = False,"#,
        1,
    );
    ws.write_build_file("auth", &build);
    let engine = ws.reopen()?;
    let found = stored(&engine, CHILD).await?;
    assert!(matches!(found, StoreLookup::Nothing), "{found:?}");
    Ok(())
}
