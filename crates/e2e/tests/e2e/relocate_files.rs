//! `heph.relocate.files(...)` from a BUILD file: what it declares, built and
//! listed by the engine. What each argument turns into is the unit tests'
//! (`pluginrelocate::functions`).

#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use futures::TryStreamExt as _;
use heph::engine::Discovery;
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use std::sync::Arc;

/// `//a:conf`, `//b/c:conf` and `//:conf`, each making `out/<file>` in its
/// package, and `//dist` with `build` and a `:consumer` of `deps` listing what
/// it is given.
fn workspace(build: &str, deps: &str) -> Workspace {
    let ws = Workspace::new();
    for (pkg, file) in [("a", "a.yml"), ("b/c", "c.yml"), ("", "root.yml")] {
        ws.write_build_file(pkg, &conf("conf", file));
    }
    ws.write_build_file(
        "dist",
        &format!(
            r#"{build}
target(name = "consumer", driver = "bash", deps = {deps}, out = "r.txt",
       run = ["for f in $SRC; do echo \"${{f##*/ws/}}=$(cat $f)\"; done > $OUT"])
"#
        ),
    );
    ws
}

fn conf(name: &str, file: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "bash", run = "printf {file} > $OUT", out = "out/{file}")
"#
    )
}

/// What `//dist:consumer` was given, sorted.
async fn consumed(ws: &Workspace) -> anyhow::Result<Vec<String>> {
    let result = ws.run("//dist:consumer").await?;
    let mut lines: Vec<String> = common::artifact_string(&result)
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    Ok(lines)
}

async fn refusal(ws: &Workspace, addr: &str) -> String {
    match ws.run(addr).await {
        Ok(_) => panic!("{addr} must fail"),
        Err(e) => format!("{e:#}"),
    }
}

/// The headline: one tree of the files of three packages, the root's among
/// them. The address it returns is a dep like another.
#[tokio::test]
async fn files_of_many_packages_make_one_tree() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
etc = heph.relocate.files(
    name = "etc",
    deps = ["//a:conf", "../b/c:conf", "//:conf"],
    include = ["{package}/out/*.yml"],
    strip_prefix = "{package}/out",
    prefix = "etc/{package}",
)
"#,
        "[etc]",
    );
    assert_eq!(
        consumed(&ws).await?,
        [
            "etc/a/a.yml=a.yml",
            "etc/b/c/c.yml=c.yml",
            "etc/root.yml=root.yml"
        ]
    );
    Ok(())
}

/// The targets it declares are the package's, as if written there.
#[tokio::test]
async fn the_declared_targets_are_listed() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.relocate.files(name = "etc", deps = ["//a:conf", "//b/c:conf"], prefix = "etc")"#,
        "[]",
    );
    let mut listed: Vec<String> = Arc::clone(&ws.engine)
        .query(
            ws.engine.new_state(),
            &Matcher::Package(PkgBuf::from("dist")),
            Discovery::Complete,
        )
        .map_ok(|addr| addr.format())
        .try_collect()
        .await?;
    listed.retain(|addr| addr.contains(":etc"));
    listed.sort();
    assert_eq!(
        listed,
        [
            "//dist:etc",
            "//dist:etc_relocate_0_a_conf",
            "//dist:etc_relocate_1_b_c_conf",
        ]
    );
    Ok(())
}

/// Named deps are selected as a group's are, one alone too. A dep under two
/// names reaches a consumer of both as one file.
#[tokio::test]
async fn named_deps_are_selected_by_name() -> anyhow::Result<()> {
    for (deps, selected, want) in [
        (
            r#"{"x": ["//a:conf"], "y": ["//b/c:conf", "//a:conf"]}"#,
            r#"[":etc|x"]"#,
            vec!["etc/a/out/a.yml=a.yml"],
        ),
        (
            r#"{"x": ["//a:conf"], "y": ["//b/c:conf", "//a:conf"]}"#,
            r#"[":etc"]"#,
            vec!["etc/a/out/a.yml=a.yml", "etc/b/c/out/c.yml=c.yml"],
        ),
        (
            r#"{"x": ["//a:conf"]}"#,
            r#"[":etc|x"]"#,
            vec!["etc/a/out/a.yml=a.yml"],
        ),
    ] {
        let ws = workspace(
            &format!(r#"heph.relocate.files(name = "etc", deps = {deps}, prefix = "etc")"#),
            selected,
        );
        let mut got = consumed(&ws).await?;
        got.dedup();
        assert_eq!(got, want, "{selected} of {deps}");
    }
    Ok(())
}

/// One dep takes `rename`, and is the target itself.
#[tokio::test]
async fn one_dep_is_the_target_itself() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.relocate.files(name = "etc", deps = ["//a:conf"], rename = "etc/{package}.yml")"#,
        r#"[":etc"]"#,
    );
    assert_eq!(consumed(&ws).await?, ["etc/a.yml=a.yml"]);
    assert_eq!(ws.get_spec("//dist:etc").await?.driver, "relocate");
    Ok(())
}

/// With no path left to move, the dep's files stay where it put them.
#[tokio::test]
async fn a_root_dep_with_nothing_to_strip_keeps_its_paths() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.relocate.files(name = "etc", deps = ["//:conf", "//a:conf"], strip_prefix = "{package}")"#,
        r#"[":etc"]"#,
    );
    assert_eq!(
        consumed(&ws).await?,
        ["out/a.yml=a.yml", "out/root.yml=root.yml"]
    );
    Ok(())
}

/// Two deps that put a file on one path: the consumer's sandbox refuses them,
/// whichever comes first.
#[tokio::test]
async fn two_deps_on_one_path_are_refused() -> anyhow::Result<()> {
    for deps in [r#"["//a:t", "//b:t"]"#, r#"["//b:t", "//a:t"]"#] {
        let ws = workspace(
            &format!(
                r#"heph.relocate.files(name = "etc", deps = {deps}, strip_prefix = "{{package}}")"#
            ),
            r#"[":etc"]"#,
        );
        ws.write_build_file("a", &conf("t", "same"));
        ws.write_build_file("b", &conf("t", "same"));
        let err = refusal(&ws, "//dist:consumer").await;
        for part in ["output collision", "out/same", "a_t", "b_t"] {
            assert!(err.contains(part), "{deps}: {part} is not in: {err}");
        }
    }
    Ok(())
}

/// A name the package already declares is the ordinary duplicate, and a bad
/// call names the function and its argument.
#[tokio::test]
async fn a_bad_call_fails_the_build_file() {
    for (build, want) in [
        (
            r#"
target(name = "etc", driver = "group", deps = [])
heph.relocate.files(name = "etc", deps = ["//a:conf"], prefix = "etc")
"#,
            ["//dist:etc is declared twice", "dist/BUILD"],
        ),
        (
            r#"
heph.relocate.files(name = "etc", deps = ["//a:conf", "//b/c:conf"], prefix = "etc")
target(name = "etc_relocate_0_a_conf", driver = "group", deps = [])
"#,
            [
                "//dist:etc_relocate_0_a_conf is declared twice",
                "dist/BUILD",
            ],
        ),
        (
            r#"heph.relocate.files(name = "etc", deps = ["//a:conf", "//b/c:conf"], rename = "x")"#,
            ["heph.relocate.files", "`rename` places the files of one"],
        ),
    ] {
        let err = refusal(&workspace(build, "[]"), "//dist:consumer").await;
        for part in want {
            assert!(err.contains(part), "{part} is not in: {err}");
        }
    }
}

/// Another name for a dep moves the names of what is declared, and no path:
/// the consumer stays cached.
#[tokio::test]
async fn renaming_a_dep_keeps_the_consumer_cached() -> anyhow::Result<()> {
    let build = |dep: &str| {
        format!(
            r#"
heph.relocate.files(name = "etc", deps = ["//a:{dep}", "//b/c:conf"], prefix = "etc")
target(name = "consumer", driver = "bash", deps = [":etc"], out = "r.txt", run = "cat $SRC > $OUT")
"#
        )
    };
    let ws = workspace("", "[]");
    let mut hashins = Vec::new();
    for (dep, file) in [("conf", "a.yml"), ("settings", "a.yml"), ("conf", "z.yml")] {
        ws.write_build_file("a", &conf(dep, file));
        ws.write_build_file("dist", &build(dep));
        let engine = ws.reopen()?;
        let meta = Arc::clone(&engine)
            .meta(engine.new_state(), &parse_addr("//dist:consumer")?)
            .await?;
        hashins.push(meta.hashin);
    }
    assert_eq!(hashins.first(), hashins.get(1), "the dep's name");
    assert_ne!(hashins.first(), hashins.get(2), "its file");
    Ok(())
}

/// What a dep hands down passes through its `relocate` and the group, at its
/// own path.
#[tokio::test]
async fn a_deps_transitive_reaches_the_consumer() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(name = "data", driver = "bash", run = "printf data > $OUT", out = "data.txt")
target(name = "lib", driver = "bash", run = "printf lib > $OUT", out = "lib.txt",
       transitive = {"deps": {"data": [":data"]}})
heph.relocate.files(name = "etc", deps = ["//a:conf", ":lib"], prefix = "etc")
target(name = "reader", driver = "bash", deps = [":etc"], out = "read.txt",
       run = "printf '%s %s' $(cat $SRC_DATA) ${SRC_DATA##*/ws/} > $OUT")
"#,
        "[]",
    );
    let result = ws.run("//dist:reader").await?;
    assert_eq!(common::artifact_string(&result), "data dist/data.txt");
    Ok(())
}
