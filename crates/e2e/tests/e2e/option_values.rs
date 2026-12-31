//! Option values that heph refuses at parse, before anything runs. Accepted,
//! each would silently mean something that its author did not write.

use crate::common::Workspace;
use crate::source_location::{fail_in, text};

/// The one failure of requesting `//p:t` when `p/BUILD` holds `build`, as text.
async fn fails(build: &str) -> String {
    let ws = Workspace::new();
    ws.write_build_file("p", build);
    ws.write_file("q/q.txt", "q");
    let rs = ws.engine.new_state_with_events(false, None);
    let failures = fail_in(&ws, &rs, &["//p:t"]).await;
    assert_eq!(failures.len(), 1, "one failure");
    failures.first().map(|f| text(f)).unwrap_or_default()
}

/// Without this error, `env = "X"` becomes a variable with an empty name, and
/// the target runs without `X`.
#[tokio::test]
async fn env_string_is_a_type_error() {
    let msg =
        fails(r#"target(name = "t", driver = "bash", run = "env > $OUT", out = "o", env = "X")"#)
            .await;
    assert!(
        msg.contains("expected {string: string} (NAME: value), got: \"X\""),
        "{msg}"
    );
}

/// Without this error, `heph.fs.glob("../q/*.txt")` from `p` returns `q/q.txt`.
/// Every caller reads that as `p/q/q.txt`, a different and missing file.
#[tokio::test]
async fn glob_outside_package_refused() {
    let msg = fails(
        r#"target(name = "t", driver = "bash", run = "echo %s > $OUT" % " ".join(heph.fs.glob("../q/*.txt")), out = "o")"#,
    )
    .await;
    assert!(
        msg.contains(
            "heph.fs.glob(\"../q/*.txt\"): a glob cannot leave its package `p`; use a target in \
             `//q` that exports them (e.g. `deps = [\"//q:files\"]`)"
        ),
        "{msg}"
    );
}

/// A `..` that comes back into the package is still inside it.
#[tokio::test]
async fn glob_back_into_own_package_accepted() {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo %s > $OUT" % " ".join(heph.fs.glob("../p/*.txt")), out = "o")"#,
    );
    ws.write_file("p/a.txt", "a");
    ws.run("//p:t")
        .await
        .expect("a glob that stays in `p` builds");
}

/// Without this error, `out = "/tmp/o"` means `p/tmp/o`, and the target fails
/// only after the run, on an `lstat`.
#[tokio::test]
async fn absolute_out_refused_at_parse() {
    let msg =
        fails(r#"target(name = "t", driver = "bash", run = "echo hi > /tmp/o", out = "/tmp/o")"#)
            .await;
    assert!(
        msg.contains("\"/tmp/o\" is absolute; outputs are relative to the package"),
        "{msg}"
    );
    assert!(!msg.contains("lstat"), "refused before the run: {msg}");
}

/// `support_files` follows the same path rule as `out`: an absolute one is
/// refused at parse too.
#[tokio::test]
async fn absolute_support_files_refused_at_parse() {
    let msg = fails(
        r#"target(name = "t", driver = "bash", run = "echo hi > $OUT", out = "o", support_files = "/tmp/lib/")"#,
    )
    .await;
    assert!(
        msg.contains("\"/tmp/lib/\" is absolute; outputs are relative to the package"),
        "{msg}"
    );
}
