//! `heph.relocate.files(...)` from a BUILD file: what it declares, built and
//! listed by the engine. What each argument turns into is the unit tests'
//! (`pluginrelocate::functions`).

#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use anyhow::Context as _;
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

/// The targets it declares are the package's, as if written there, and a label
/// finds the one the caller named.
#[tokio::test]
async fn the_declared_targets_are_listed() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.relocate.files(name = "etc", deps = ["//a:conf", "//b/c:conf"], prefix = "etc",
                               labels = ["conf"], doc = "The configuration.")"#,
        "[]",
    );
    for (matcher, want) in [
        (
            Matcher::Package(PkgBuf::from("dist")),
            vec!["//dist:etc", "//dist:etc_relocate_0_deps"],
        ),
        (Matcher::Label("conf".to_string()), vec!["//dist:etc"]),
    ] {
        let mut listed: Vec<String> = Arc::clone(&ws.engine)
            .query(ws.engine.new_state(), &matcher, Discovery::Complete)
            .map_ok(|addr| addr.format())
            .try_collect()
            .await?;
        listed.retain(|addr| addr.contains(":etc"));
        listed.sort();
        assert_eq!(listed, want, "{matcher:?}");
    }
    Ok(())
}

/// Named deps are selected as a group's are, one alone too, and a list, being
/// one `relocate`, takes a filter.
#[tokio::test]
async fn a_consumer_takes_a_part() -> anyhow::Result<()> {
    let (a, c) = ("etc/a/out/a.yml=a.yml", "etc/b/c/out/c.yml=c.yml");
    let dict = r#"{"x": ["//a:conf"], "y": ["//b/c:conf"]}"#;
    for (deps, selected, want) in [
        (dict, ":etc|x", vec![a]),
        (dict, ":etc", vec![a, c]),
        (r#"{"x": ["//a:conf"]}"#, ":etc|x", vec![a]),
        (
            r#"["//a:conf", "//b/c:conf"]"#,
            ":etc[etc/b/c/out/c.yml]",
            vec![c],
        ),
    ] {
        let ws = workspace(
            &format!(r#"heph.relocate.files(name = "etc", deps = {deps}, prefix = "etc")"#),
            &format!(r#"["{selected}"]"#),
        );
        assert_eq!(consumed(&ws).await?, want, "{selected} of {deps}");
    }
    Ok(())
}

/// Two deps may reach one file: it is no collision with itself.
#[tokio::test]
async fn deps_may_overlap() -> anyhow::Result<()> {
    for (deps, want) in [
        (
            r#"[glob("conf/*"), file("conf/a")]"#,
            vec!["etc/dist/conf/a=a", "etc/dist/conf/b=b"],
        ),
        (
            r#"[":t", ":group_with_t"]"#,
            vec!["etc/dist/x=x", "etc/dist/y=y"],
        ),
        (r#"[":t", ":t|x"]"#, vec!["etc/dist/x=x", "etc/dist/y=y"]),
        (r#"[":t|x", "//dist:t|x"]"#, vec!["etc/dist/x=x"]),
        (
            r#"[":t[dist/x]", ":group_with_t|only"]"#,
            vec!["etc/dist/x=x", "etc/dist/y=y"],
        ),
    ] {
        let ws = workspace(
            &format!(
                r#"
target(name = "t", driver = "bash", out = {{"x": "x", "y": "y"}},
       run = "printf x > $OUT_X; printf y > $OUT_Y")
target(name = "group_with_t", driver = "group", deps = {{"only": [":t"]}})
heph.relocate.files(name = "etc", deps = {deps}, prefix = "etc")
"#
            ),
            r#"[":etc"]"#,
        );
        ws.write_file("dist/conf/a", "a");
        ws.write_file("dist/conf/b", "b");
        let mut got = consumed(&ws).await.with_context(|| deps.to_string())?;
        // `$SRC` lists a file once per artifact it is in.
        got.dedup();
        assert_eq!(got, want, "{deps}");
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

/// Two files on one path, whichever dep comes first: the `relocate` refuses
/// them in one set. In two it is the consumer's sandbox, which does not take
/// one file from two sets either.
#[tokio::test]
async fn two_files_on_one_path_are_refused() {
    let one_set = [
        "path collision",
        "'a/out/same' of //a:t",
        "'b/out/same' of //b:t",
    ];
    let two_sets = [
        "output collision",
        "//dist:etc_relocate_0",
        "//dist:etc_relocate_1",
    ];
    let onto_x = r#"rename = {"a/out/same": "x", "b/out/same": "x"}"#;
    let by_package = r#"strip_prefix = "{package}""#;
    for (deps, option, want) in [
        (r#"["//a:t", "//b:t"]"#, onto_x, one_set),
        (r#"["//b:t", "//a:t"]"#, onto_x, one_set),
        (r#"["//a:t", "//b:t"]"#, by_package, two_sets),
        (r#"["//b:t", "//a:t"]"#, by_package, two_sets),
        (
            r#"{"x": ["//a:t"], "y": ["//a:t"]}"#,
            r#"prefix = "etc""#,
            two_sets,
        ),
    ] {
        let ws = workspace(
            &format!(r#"heph.relocate.files(name = "etc", deps = {deps}, {option})"#),
            r#"[":etc"]"#,
        );
        ws.write_build_file("a", &conf("t", "same"));
        ws.write_build_file("b", &conf("t", "same"));
        let err = refusal(&ws, "//dist:consumer").await;
        for part in want {
            assert!(err.contains(part), "{deps}: {part} is not in: {err}");
        }
    }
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
target(name = "etc_relocate_0_deps", driver = "group", deps = [])
"#,
            ["//dist:etc_relocate_0_deps is declared twice", "dist/BUILD"],
        ),
        (
            r#"heph.relocate.files(name = "etc", deps = [glob("*")], prefix = "{package}")"#,
            ["heph.relocate.files", "Write the package out"],
        ),
    ] {
        let err = refusal(&workspace(build, "[]"), "//dist:consumer").await;
        for part in want {
            assert!(err.contains(part), "{part} is not in: {err}");
        }
    }
}

/// Another name for a dep moves no path: the consumer stays cached, whatever
/// the function declares for these deps.
#[tokio::test]
async fn renaming_a_dep_keeps_the_consumer_cached() -> anyhow::Result<()> {
    for (deps, prefix) in [
        (r#"["//a:DEP", "//b/c:conf"]"#, "etc"),
        (r#"["//a:DEP", "//b/c:conf"]"#, "etc/{package}"),
        (r#"{"x": ["//a:DEP"], "y": ["//b/c:conf"]}"#, "etc"),
    ] {
        let ws = workspace("", "[]");
        let mut hashins = Vec::new();
        for (dep, file) in [("conf", "a.yml"), ("settings", "a.yml"), ("conf", "z.yml")] {
            let deps = deps.replace("DEP", dep);
            ws.write_build_file("a", &conf(dep, file));
            ws.write_build_file(
                "dist",
                &format!(
                    r#"
heph.relocate.files(name = "etc", deps = {deps}, prefix = "{prefix}")
target(name = "consumer", driver = "bash", deps = [":etc"], out = "r.txt", run = "cat $SRC > $OUT")
"#
                ),
            );
            let engine = ws.reopen()?;
            let meta = Arc::clone(&engine)
                .meta(engine.new_state(), &parse_addr("//dist:consumer")?)
                .await?;
            hashins.push(meta.hashin);
        }
        assert_eq!(hashins.first(), hashins.get(1), "{deps}: the dep's name");
        assert_ne!(hashins.first(), hashins.get(2), "{deps}: its file");
    }
    Ok(())
}

/// What a dep hands down passes through the group and the `relocate`, at its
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
