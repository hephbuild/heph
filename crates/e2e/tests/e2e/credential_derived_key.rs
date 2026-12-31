//! What `heph auth status` and `explain` read for a credential whose source
//! names another credential, its parent. A run stores the entry under a key that
//! includes the parent's key. The commands find that entry without acquiring
//! the parent.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, run_drain};
use heph::commands::auth::status_row;
use heph::engine::Engine;
use heph::engine::credential::{StoreLookup, parse_for_fetch};
use heph::htaddr::{Addr, parse_addr};
use std::sync::Arc;
use std::time::Duration;

const CHILD: &str = "//auth:child";
const CONTROL: &str = "//auth:control";

/// Three credentials:
///
/// - `//auth:parent` passes `parent_file` through. It has no expiry, so it is
///   never stored.
/// - `//auth:child` is an `exec` source that names the parent. It is kept for
///   an hour, so its entry is keyed on the parent's key.
/// - `//auth:control` is the same as the child, with no parent.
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

/// A run stores the material of `//auth:child` under a key that includes the
/// key of `//auth:parent`. Another process finds that entry, as it finds the
/// entry of `//auth:control`.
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

    // The declaration of the parent changes, so its key and the child's key
    // change too. A run would acquire again, so the lookup must not report the
    // old entry as the one a run would use. The store still holds that entry,
    // so the lookup says that the key depends on the parent, not that nothing
    // is held.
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

/// `heph auth status` shows the entry of the derived credential as held, with
/// its expiry, as it does for the control. After the parent's key changes, the
/// row says that the key depends on the parent, not only `not checked`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_reads_a_derived_credentials_entry_or_says_it_depends_on_its_parent()
-> anyhow::Result<()> {
    let ws = workspace();
    for addr in ["//app:use", "//app:use_control"] {
        let out =
            tokio::time::timeout(Duration::from_secs(60), run_drain(&ws.engine, addr)).await?;
        assert_eq!(out.trim(), "ok", "{addr}");
    }

    let engine = ws.reopen()?;
    for addr in [CONTROL, CHILD] {
        let (line, json) = status_row(&engine, &parse_addr(addr)?).await?;
        assert_eq!(json["state"], "ok", "{addr}: {json}");
        assert_eq!(json["material"], "held", "{addr}: {json}");
        assert!(json["expires_at"].is_string(), "{addr}: {json}");
        assert!(json.get("parents").is_none(), "{addr}: {json}");
        assert!(line.contains("held, expires "), "{addr}: {line}");
    }

    let other = ws.dir.path().join("secrets/other.txt");
    ws.write_build_file("auth", &auth_build(&other.display().to_string()));
    let engine = ws.reopen()?;
    let (line, json) = status_row(&engine, &parse_addr(CHILD)?).await?;
    assert_eq!(json["state"], "ok", "{json}");
    assert_eq!(json["material"], "depends_on_parent", "{json}");
    assert_eq!(
        json["parents"],
        serde_json::json!(["//auth:parent"]),
        "{json}"
    );
    assert!(json.get("expires_at").is_none(), "{json}");
    assert!(
        line.contains(
            "not checked: the key depends on //auth:parent, which `status` does not acquire"
        ),
        "{line}"
    );
    Ok(())
}

/// A source that names a credential with `persist = False` keeps nothing on
/// disk. The lookup finds nothing, whatever the store holds.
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
