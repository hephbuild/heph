//! Two inputs of one target that get in each other's way, through the real
//! drivers and cache.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;

/// `:tree` brings the link `tree/to -> real`, and `:below` a file under
/// `tree/to`. Placed first, the link sends the file into `tree/real`; placed
/// second, it finds a directory in its place. Both orders are refused, linked
/// or copied, with the same words.
#[tokio::test]
async fn a_file_below_another_deps_link_is_refused_in_either_order() -> anyhow::Result<()> {
    for read_only in ["", r#"read_only_deps = ["a", "b"],"#] {
        for deps in [
            r#"{"a": [":tree"], "b": [":below"]}"#,
            r#"{"a": [":below"], "b": [":tree"]}"#,
        ] {
            let ws = Workspace::new();
            ws.write_build_file(
                "p",
                &format!(
                    r#"
target(name = "tree", driver = "bash", out = "tree/",
       run = "mkdir -p tree/real && echo y > tree/real/y && ln -s real tree/to")
target(name = "below", driver = "bash", out = "tree/to/x",
       run = "mkdir -p tree/to && echo x > tree/to/x")
target(name = "t", driver = "bash", deps = {deps}, {read_only} out = "out",
       run = "ls -R tree > out")
"#
                ),
            );
            let Err(err) = ws.run("//p:t").await else {
                anyhow::bail!("the two deps must be refused: {deps} {read_only}");
            };
            let msg = format!("{err:#}");
            assert!(
                msg.contains("p/tree/to is a symlink to 'real' in //p:tree, and //p:below brings")
                    && msg.contains("p/tree/to/x, which is below it"),
                "must name both deps and both paths: {msg}"
            );
        }
    }
    Ok(())
}

/// The same with a source file below the link: read without a lock file, it is
/// still named, and the failure is that of the target that has both.
#[tokio::test]
async fn a_source_file_below_a_deps_link_is_refused_for_the_target_with_both() -> anyhow::Result<()>
{
    for deps in [
        r#"[":tree", file("tree/to/x")]"#,
        r#"[file("tree/to/x"), ":tree"]"#,
    ] {
        let ws = Workspace::new();
        ws.write_file("p/tree/to/x", "x");
        ws.write_build_file(
            "p",
            &format!(
                r#"
target(name = "tree", driver = "bash", out = "tree/",
       run = "mkdir -p tree/real && echo y > tree/real/y && ln -s real tree/to")
target(name = "t", driver = "bash", deps = {deps}, out = "out", run = "ls -R tree > out")
"#
            ),
        );
        let Err(err) = ws.run("//p:t").await else {
            anyhow::bail!("the two deps must be refused: {deps}");
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("//p:t")
                && msg
                    .contains("p/tree/to is a symlink to 'real' in //p:tree, and //@heph/fs:file")
                && msg.contains("p/tree/to/x, which is below it"),
            "must name the target, both deps and both paths: {msg}"
        );
    }
    Ok(())
}

/// Two outputs of one target that hold the same links are no clash. Whether they
/// are is read from the headers of what the cache has, a link's included.
#[tokio::test]
async fn two_outputs_of_one_target_with_the_same_links_agree() -> anyhow::Result<()> {
    for read_only in ["", r#"read_only_deps = ["a", "b"],"#] {
        let ws = Workspace::new();
        ws.write_build_file(
            "p",
            &format!(
                r#"
target(name = "tree", driver = "bash",
       out = {{"a": ["tree/"], "b": ["tree/to", "tree/f", "tree/real/y"]}},
       run = "mkdir -p tree/real && printf y > tree/real/y && printf z > tree/z && ln -s real tree/to && ln -s real/y tree/f")
target(name = "t", driver = "bash", out = "out", {read_only}
       deps = {{"a": [":tree|a"], "b": [":tree|b"]}},
       run = "cat tree/real/y tree/to/y tree/f tree/z > out")
"#
            ),
        );
        let result = ws.run("//p:t").await?;
        assert_eq!(common::artifact_string(&result), "yyyz", "{read_only}");
    }
    Ok(())
}

/// A file of the workspace reached through a linked directory by `file()`,
/// beside a glob over the tree the link is in: the glob leaves the link out,
/// so nothing is in the file's way. A linked script both bring has one mode.
#[tokio::test]
async fn a_glob_and_a_file_of_one_workspace_tree_agree() -> anyhow::Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let ws = Workspace::new();
    ws.write_file("p/src/real/x.txt", "x");
    ws.write_file("p/src/run.sh", "true");
    let src = ws.dir.path().join("p/src");
    std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o755))?;
    symlink("real", src.join("to"))?;
    symlink("run.sh", src.join("linked.sh"))?;
    ws.write_build_file(
        "p",
        r#"
target(name = "t", driver = "bash", out = "out",
       deps = [glob("src/**/*"), file("src/to/x.txt"), file("src/real/x.txt"), file("src/linked.sh")],
       run = "test -x src/linked.sh && cat src/to/x.txt src/real/x.txt > out")
"#,
    );
    let result = ws.run("//p:t").await?;
    assert_eq!(common::artifact_string(&result), "xx");
    Ok(())
}
