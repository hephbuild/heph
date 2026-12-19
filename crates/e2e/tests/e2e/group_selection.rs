//! A `|group` selection names a group its dep declares, for every kind of
//! input (K3, `group-scoped-dep-keys.md`): expansion refuses one that does not,
//! with an error naming the declarer, the input as written, the dep and the
//! groups it declares. Accepted, a typo'd selection would key and stage
//! nothing of the dep, and say nothing.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;

/// `:a` declares two output groups, `bin` and `data`.
const DEP_A: &str = r#"
target(name = "a", driver = "bash", out = {"bin": "bin.txt", "data": "data.txt"},
       run = "echo b > $OUT_BIN; echo d > $OUT_DATA")
"#;

/// Build `addr` and return its error, rendered with its chain.
async fn build_err(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    match ws.run(addr).await {
        Ok(_) => anyhow::bail!("{addr} built; want a refusal"),
        Err(e) => Ok(format!("{e:#}")),
    }
}

// TODO(group-scoped-dep-keys D13): `hash_deps = [":G|tpyo"]` through a
// single-dep `G`, and a typo'd member group inside a *named* group, join this
// table with `select`.
#[tokio::test]
async fn undeclared_group_fails_for_every_input_kind() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "hash", driver = "bash", out = "o.txt", hash_deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "dep", driver = "bash", out = "o.txt", deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "rt", driver = "bash", out = "o.txt", runtime_deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "tool", driver = "bash", out = "o.txt", tools = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "read", driver = "exec", out = "o.txt",
       run = ["sh", "-c", "printf '%s' '${read://p:a|tpyo}' > o.txt"])
target(name = "G", driver = "group", deps = [":a|tpyo"])
target(name = "member", driver = "bash", out = "o.txt", deps = [":G"],
       run = "echo > $OUT")
target(name = "near", driver = "bash", out = "o.txt", hash_deps = [":a|dat"],
       run = "echo > $OUT")
"#
        ),
    );

    // The pinned texts: agents match on them.
    let cases = [
        (
            "//p:hash",
            r#"//p:hash: input "//p:a|tpyo" in `hash_deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:dep",
            r#"//p:dep: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:rt",
            r#"//p:rt: input "//p:a|tpyo" in `runtime_deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:tool",
            r#"//p:tool: input "//p:a|tpyo" in `tools`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:read",
            r#"//p:read: input "//p:a|tpyo" in `${read://}`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        // A group member is checked where the group lists it: the group is
        // the declarer.
        (
            "//p:member",
            r#"//p:G: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:near",
            r#"//p:near: input "//p:a|dat" in `hash_deps`: //p:a declares no output group "dat" (it declares "bin", "data"); did you mean "data"?"#,
        ),
    ];
    for (addr, want) in cases {
        let err = build_err(&ws, addr).await?;
        assert!(
            err.contains(want),
            "{addr}: want the pinned refusal\n  {want}\ngot\n  {err}"
        );
    }

    // No hint when nothing is near: the message ends at the declared groups.
    let err = build_err(&ws, "//p:hash").await?;
    assert!(!err.contains("did you mean"), "no near group; got {err}");
    Ok(())
}
