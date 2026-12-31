//! The grammar of target names: the address parser's rules (no `@`, `:`, `|` or
//! space) and no `/`, because a name is a directory of the cache. `target()`
//! checks a name, and the engine checks the name in every provider's spec again:
//! a loaded plugin's provider never runs the check in `target()`.

use crate::common::Workspace;
use crate::source_location::{fail_in, text};
use heph::pluginstatictarget::Target;
use std::collections::HashMap;

/// The one failure of requesting `//c:ok` when `c/BUILD` declares a target
/// named `name` (a Starlark literal), as text.
async fn declare(name: &str) -> String {
    let ws = Workspace::new();
    ws.write_build_file(
        "c",
        &format!(
            "target(name = {name}, driver = \"bash\", run = \"echo ok > $OUT\", out = \"o.txt\")\n\
             target(name = \"ok\", driver = \"bash\", run = \"echo ok > $OUT\", out = \"o.txt\")\n"
        ),
    );
    let rs = ws.engine.new_state_with_events(false, None);
    only(fail_in(&ws, &rs, &["//c:ok"]).await)
}

const RULE: &str = "a name may not contain `@`, `:`, `|`, `/` or a space";

async fn assert_refused(name: &str, shown: &str, what: &str) {
    let msg = declare(&format!("{name:?}")).await;
    let want = format!("target name `{shown}` contains {what}; {RULE}");
    assert!(msg.contains(&want), "want {want:?} in: {msg}");
}

#[tokio::test]
async fn name_with_space_refused() {
    assert_refused("a b", "a b", "a space").await;
}

#[tokio::test]
async fn name_with_colon_refused() {
    assert_refused("a:b", "a:b", "`:`").await;
}

#[tokio::test]
async fn name_with_slash_refused() {
    assert_refused("a/b", "a/b", "`/`").await;
}

#[tokio::test]
async fn name_with_at_refused() {
    assert_refused("a@b", "a@b", "`@`").await;
}

#[tokio::test]
async fn name_with_pipe_refused() {
    assert_refused("a|b", "a|b", "`|`").await;
}

/// The error for a non-string `name` gives its type and value. Without this
/// check, the name is dropped and reported as an empty one.
#[tokio::test]
async fn non_string_name_refused_with_type() {
    let msg = declare("1").await;
    assert!(
        msg.contains("target() `name` must be a string, not int `1`"),
        "{msg}"
    );
}

/// The `out` of a target the engine resolves and builds.
async fn builds(ws: &Workspace, addr: &str) -> String {
    crate::common::run_drain(&ws.engine, addr).await
}

#[tokio::test]
async fn unicode_name_accepted() {
    let ws = Workspace::new();
    ws.write_build_file(
        "c",
        "target(name = \"café-ü\", driver = \"bash\", run = \"echo ok > $OUT\", out = \"o.txt\")\n",
    );
    assert!(!builds(&ws, "//c:café-ü").await.is_empty());
}

/// A `heph.core.matrix` cell's name is the caller's string, and the usual
/// shape (`.`, `=`, `,`, `-`) stays valid.
#[tokio::test]
async fn matrix_cell_name_accepted() {
    let ws = Workspace::new();
    ws.write_build_file(
        "c",
        r#"
def _cell(go, os):
    n = "build.go=" + go + ",os=" + os
    target(name = n, driver = "bash", run = "echo " + go + " > $OUT", out = "o.txt")
    return ":" + n

M = heph.core.matrix(axes = {"go": ["1.23"], "os": ["linux-amd64"]}, cell = _cell)
"#,
    );
    assert!(
        !builds(&ws, "//c:build.go=1.23,os=linux-amd64")
            .await
            .is_empty()
    );
}

/// A package is a directory, so `//PKG:abc` for `//pkg:abc` follows the case
/// sensitivity of the filesystem. On a case-sensitive one (Linux) it is not
/// found. On a case-insensitive one (macOS's default APFS) it reads `pkg/BUILD`
/// and builds as a second target with its own def hash. This difference is
/// deliberate, so the test checks the filesystem of its tempdir and asserts the
/// result for it.
#[tokio::test]
async fn case_variant_addr_follows_fs_case_sensitivity() {
    let ws = Workspace::new();
    ws.write_build_file(
        "pkg",
        "target(name = \"abc\", driver = \"bash\", run = \"echo ok > $OUT\", out = \"o.txt\")\n",
    );
    let folds = crate::common::root(&ws).join("PKG").join("BUILD").exists();
    if folds {
        assert!(!builds(&ws, "//PKG:abc").await.is_empty());
    } else {
        // By address, as `heph run //PKG:abc` asks: a matcher is a query,
        // which skips an address that does not exist.
        let rs = ws.engine.new_state_with_events(false, None);
        let res = std::sync::Arc::clone(&ws.engine)
            .result_addr(
                rs.clone(),
                &crate::source_location::addr("//PKG:abc"),
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await;
        assert!(res.is_err(), "//PKG:abc must fail");
        let msg = only(rs.take_failures());
        assert!(
            msg.contains("not found: //PKG:abc"),
            "not found, as written: {msg}"
        );
    }
}

/// A static provider's target: it never runs `target()`'s check.
fn provided(addr: &str) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "bash".to_string(),
        run: Some("echo ok > $OUT".to_string()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
        ..Default::default()
    }
}

/// The one failure of requesting `addr` from a provider that serves it.
async fn provider_refuses(addr: &str) -> String {
    let ws = Workspace::with_static(vec![provided(addr)]).expect("workspace");
    let rs = ws.engine.new_state_with_events(false, None);
    only(fail_in(&ws, &rs, &[addr]).await)
}

/// The text of the one failure in `failures`.
fn only(failures: Vec<std::sync::Arc<hplugin::error::TargetFailure>>) -> String {
    assert_eq!(failures.len(), 1, "one failure");
    failures.first().map(|f| text(f)).unwrap_or_default()
}

/// `//p:a/b` would cache inside `//p:a`'s directory.
#[tokio::test]
async fn provider_spec_name_with_slash_refused() {
    let msg = provider_refuses("//p:a/b").await;
    assert!(
        msg.contains(&format!("target name `a/b` contains `/`; {RULE}")),
        "{msg}"
    );
}

/// `x/../../../y` would cache outside `<home>/cache`.
#[tokio::test]
async fn provider_spec_name_dotdot_refused() {
    let msg = provider_refuses("//p:x/../../../y").await;
    assert!(
        msg.contains(&format!("target name `x/../../../y` contains `/`; {RULE}")),
        "{msg}"
    );
}
