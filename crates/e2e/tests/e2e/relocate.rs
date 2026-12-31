//! End-to-end coverage for the `relocate` driver, which re-exports the files of
//! one dep at other paths, without copying their bytes.
//!
//! These tests hold what no unit test can reach:
//! - a file lands at its new path inside a consuming target's sandbox;
//! - the paths are in the consumer's cache key;
//! - the dep reference selects what is relocated;
//! - what a dep hands down still arrives.

#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use heph::engine::Engine;
use heph::engine::event::BuildEventKind;
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::sync::Arc;

const PKG: &str = "reloc";

async fn hashin(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    let rs = ws.engine.new_state();
    let meta = ws.engine.clone().meta(rs, &parse_addr(addr)?).await?;
    Ok(meta.hashin)
}

/// The paths `addr` emits, sorted.
async fn paths(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<String>> {
    let result = ws.run(addr).await?;
    let mut paths: Vec<String> = common::artifact_paths(&result)
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    paths.sort();
    Ok(paths)
}

/// The content of what `addr` makes.
async fn output(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    let result = ws.run(addr).await?;
    Ok(common::artifact_string(&result))
}

/// The error building `addr` ends with.
async fn refusal(ws: &Workspace, addr: &str) -> String {
    match ws.run(addr).await {
        Ok(_) => panic!("{addr} must fail"),
        Err(e) => format!("{e:#}"),
    }
}

/// A workspace of `//reloc`, whose `:bin` makes `build/out/server`,
/// `build/out/sub/x.so` and `notes.txt`, and of the targets in `build`.
fn workspace(build: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        &format!(
            r#"
target(
    name = "bin",
    driver = "bash",
    run = "mkdir -p build/out/sub; printf elf > build/out/server; printf so > build/out/sub/x.so; printf txt > notes.txt",
    out = ["build/out/server", "build/out/sub/x.so", "notes.txt"],
)
{build}"#
        ),
    );
    ws
}

/// A file produced at `build/out/server` is visible to a consumer at
/// `lib/server`.
#[tokio::test]
async fn a_relocated_file_reaches_the_consumers_sandbox_at_the_new_path() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(
    name = "dist",
    driver = "relocate",
    dep = ":bin[**/server]",
    strip_prefix = "reloc/build/out",
    prefix = "lib",
)
target(
    name = "consumer",
    driver = "bash",
    run = ["{ cat \"$SRC_DIST\"; echo \" at=$SRC_DIST\"; } > $OUT"],
    out = "result.txt",
    deps = {"dist": [":dist"]},
)
"#,
    );

    let content = output(&ws, "//reloc:consumer").await?;
    assert!(content.starts_with("elf at="), "{content:?}");
    assert!(
        content.trim_end().ends_with("/ws/lib/server"),
        "{content:?}"
    );
    Ok(())
}

/// Each option, and the `[filter]` of the reference, as the engine hands them
/// to the driver.
#[tokio::test]
async fn options_place_the_files_of_the_dep() -> anyhow::Result<()> {
    for (args, want) in [
        (
            r#"dep = ":bin", include = ["reloc/build/**"], strip_prefix = "reloc/build/out", prefix = "lib""#,
            vec!["lib/server", "lib/sub/x.so"],
        ),
        (
            r#"dep = ":bin", exclude = ["**/*.so"]"#,
            vec!["reloc/build/out/server", "reloc/notes.txt"],
        ),
        (
            r#"dep = ":bin", include = ["**/*.so"], rename = "lib/libx.so""#,
            vec!["lib/libx.so"],
        ),
        (
            r#"dep = ":bin", rename = {"reloc/notes.txt": "NOTES"}, strip_prefix = "reloc/build""#,
            vec!["NOTES", "out/server", "out/sub/x.so"],
        ),
        (
            r#"dep = "//reloc:bin[**/server,reloc/notes.txt]", prefix = "x""#,
            vec!["x/reloc/build/out/server", "x/reloc/notes.txt"],
        ),
    ] {
        let ws = workspace(&format!(
            "target(name = \"dist\", driver = \"relocate\", {args})"
        ));
        assert_eq!(paths(&ws, "//reloc:dist").await?, want, "{args}");
    }
    Ok(())
}

/// An option that applies to nothing fails the build. The error names the target
/// and the paths of the dep that a `[filter]` leaves.
#[tokio::test]
async fn an_option_that_applies_to_nothing_fails_with_the_paths_there_are() -> anyhow::Result<()> {
    for (args, want) in [
        (
            r#"dep = ":bin", strip_prefix = "nowhere""#,
            ["nowhere", "reloc/build/out/server"],
        ),
        // No package is prepended to an option.
        (
            r#"dep = ":bin[**/server]", strip_prefix = "build/out""#,
            ["build/out", "reloc/build/out/server"],
        ),
        (
            r#"dep = ":bin[**/server]", include = ["**/*.so"]"#,
            ["**/*.so", "reloc/build/out/server"],
        ),
        (
            r#"dep = ":bin", rename = "bin/server""#,
            ["reloc/build/out/server", "include"],
        ),
    ] {
        let ws = workspace(&format!(
            "target(name = \"dist\", driver = \"relocate\", {args})"
        ));
        let err = refusal(&ws, "//reloc:dist").await;
        for part in ["//reloc:dist", want[0], want[1]] {
            assert!(err.contains(part), "{args}: {part} is not in: {err}");
        }
    }
    Ok(())
}

/// When the reference selects one of the dep's output groups, only that group
/// is relocated.
#[tokio::test]
async fn a_selected_output_group_is_all_that_is_relocated() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(name = "bin", driver = "bash", out = {"x": "out/x.txt", "y": "out/y.txt"},
       run = "mkdir -p out; printf x > $OUT_X; printf y > $OUT_Y")
target(name = "one", driver = "relocate", dep = ":bin|x", rename = "one.txt")
target(name = "all", driver = "relocate", dep = ":bin", strip_prefix = "reloc/out")
"#,
    );
    assert_eq!(paths(&ws, "//reloc:one").await?, ["one.txt"]);
    assert_eq!(paths(&ws, "//reloc:all").await?, ["x.txt", "y.txt"]);
    Ok(())
}

/// The path options of a target are in its consumers' keys, through a dep and
/// through a tool reference alike. Nothing else of the target moves those keys.
#[tokio::test]
async fn the_paths_are_in_the_consumers_key() -> anyhow::Result<()> {
    for reference in ["deps", "tools"] {
        let key = async |rename: &str| {
            let ws = workspace(&format!(
                r#"
target(name = "g", driver = "relocate", dep = ":bin[**/server]", rename = "{rename}")
target(name = "consumer", driver = "bash", run = "ls > $OUT", out = "r.txt", {reference} = [":g"])
"#
            ));
            hashin(&ws, "//reloc:consumer").await
        };
        let t1 = key("t1").await?;
        assert_eq!(key("t1").await?, t1, "{reference}: the same options");
        assert_eq!(key("./t1/").await?, t1, "{reference}: another spelling");
        assert_ne!(key("t2").await?, t1, "{reference}: another path");
    }
    Ok(())
}

/// The targets a build of `addr` in `engine` runs, sorted.
async fn runs(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Vec<String>> {
    let (result, events) =
        common::run_drain_events(engine, &Matcher::Addr(parse_addr(addr)?)).await;
    let result = result?;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    // The result holds read locks that the next engine would wait on.
    drop(result);
    let mut ran: Vec<String> = events
        .into_iter()
        .filter_map(|ev| match ev.kind {
            BuildEventKind::ExecuteStart { addr, .. } => Some(addr),
            _ => None,
        })
        .collect();
    ran.sort();
    Ok(ran)
}

/// Relocating stores no bytes: a second build runs the `relocate` again, and
/// neither its dep nor its consumer.
#[tokio::test]
async fn a_relocate_runs_again_and_its_dep_does_not() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(name = "dist", driver = "relocate", dep = ":bin", prefix = "x")
target(name = "consumer", driver = "bash", run = "cat ../x/reloc/notes.txt > $OUT", out = "r.txt", deps = [":dist"])
"#,
    );
    assert_eq!(
        runs(&ws.engine, "//reloc:consumer").await?,
        ["//reloc:bin", "//reloc:consumer", "//reloc:dist"]
    );
    let next = ws.reopen()?;
    assert_eq!(runs(&next, "//reloc:consumer").await?, ["//reloc:dist"]);
    Ok(())
}

/// A group of relocates from several packages puts their files in one tree. Each
/// relocate has its own options.
#[tokio::test]
async fn a_group_of_relocates_makes_one_tree() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "bin", driver = "bash", run = "printf app > $OUT", out = "build/server")
target(name = "dist", driver = "relocate", dep = ":bin", strip_prefix = "app/build", prefix = "release")
"#,
    );
    ws.write_build_file(
        "web",
        r#"
target(name = "assets", driver = "bash", run = "printf css > $OUT", out = "site.css")
target(name = "dist", driver = "relocate", dep = ":assets", prefix = "release")
target(name = "all", driver = "group", deps = ["//app:dist", ":dist"])
target(
    name = "consumer",
    driver = "bash",
    run = ["cat \"$LIST_SRC_DIST\" > $OUT"],
    out = "result.txt",
    deps = {"dist": [":all"]},
)
"#,
    );
    let listed = output(&ws, "//web:consumer").await?;
    for path in ["/ws/release/server", "/ws/release/web/site.css"] {
        assert!(listed.contains(path), "{path} is not in {listed:?}");
    }
    Ok(())
}

/// A `group` counts as one dep: its members' files are one set, and every option
/// applies to that set. A name in the group selects some of the files.
#[tokio::test]
async fn a_groups_files_are_one_set() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(name = "a", driver = "bash", run = "printf a > $OUT", out = "out/a")
target(name = "b", driver = "bash", run = "printf b > $OUT", out = "out/b")
target(name = "g", driver = "group", deps = {"one": [":a"], "two": [":b"]})
target(name = "all", driver = "relocate", dep = ":g", strip_prefix = "reloc/out", prefix = "etc")
target(name = "one", driver = "relocate", dep = ":g|one", rename = "just/a")
target(name = "sole", driver = "relocate", dep = ":g", rename = "just/a")
"#,
    );
    assert_eq!(paths(&ws, "//reloc:all").await?, ["etc/a", "etc/b"]);
    assert_eq!(paths(&ws, "//reloc:one").await?, ["just/a"]);
    let err = refusal(&ws, "//reloc:sole").await;
    assert!(err.contains("reloc/out/a, reloc/out/b"), "{err}");
    Ok(())
}

/// Two different files on one path fail the target, whether they come from one
/// dep or from two members of a group. The error names both producers.
#[tokio::test]
async fn two_files_on_one_path_fail_the_target() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(name = "one_dep", driver = "relocate", dep = ":bin",
       rename = {"reloc/build/out/server": "x", "reloc/notes.txt": "x"})
target(name = "a", driver = "bash", run = "printf a > $OUT", out = "same")
target(name = "b", driver = "bash", run = "printf b > $OUT", out = "same")
target(name = "g", driver = "group", deps = [":a", ":b"])
target(name = "members", driver = "relocate", dep = ":g", prefix = "etc")
"#,
    );
    let err = refusal(&ws, "//reloc:one_dep").await;
    for part in ["collision", "reloc/build/out/server", "reloc/notes.txt"] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    let err = refusal(&ws, "//reloc:members").await;
    for part in ["collision", "//reloc:a", "//reloc:b", "etc/reloc/same"] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    Ok(())
}

/// One file reached twice is not a collision. This holds for one producer listed
/// twice, and for two fs targets, which only expose the workspace.
#[tokio::test]
async fn one_file_reached_twice_is_one_file() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("reloc/conf/a.cfg", "a");
    ws.write_file("reloc/conf/b.cfg", "b");
    ws.write_build_file(
        PKG,
        r#"
target(name = "t", driver = "bash", run = "printf t > $OUT", out = "t.txt")
target(name = "h", driver = "group", deps = [":t"])
target(name = "g", driver = "group", deps = [":t", ":h", glob("conf/*.cfg"), file("conf/a.cfg")])
target(name = "dist", driver = "relocate", dep = ":g", strip_prefix = "reloc", prefix = "etc")
target(name = "consumer", driver = "bash", deps = [":dist"], out = "r.txt",
       run = ["cat $SRC > $OUT"])
"#,
    );
    let mut got = paths(&ws, "//reloc:dist").await?;
    got.dedup();
    assert_eq!(got, ["etc/conf/a.cfg", "etc/conf/b.cfg", "etc/t.txt"]);
    let content = output(&ws, "//reloc:consumer").await?;
    assert!(
        content.starts_with("a") && content.ends_with("t"),
        "{content}"
    );
    Ok(())
}

/// What a dep hands down in `transitive` reaches the consumer of its relocated
/// files, at the paths it was given. A `relocate` is not a transparent target, so
/// the engine asks its driver (`Driver::forwards_transitive`).
#[tokio::test]
async fn a_relocated_dep_hands_down_its_transitive_deps() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(name = "data", driver = "bash", run = "printf data > $OUT", out = "data.txt")
target(
    name = "lib",
    driver = "bash",
    run = "printf lib > $OUT",
    out = "lib.txt",
    transitive = {"deps": {"data": [":data"]}},
)
target(name = "dist", driver = "relocate", dep = ":lib", prefix = "release")
target(
    name = "consumer",
    driver = "bash",
    run = ["printf '%s %s %s' \"$(cat $SRC_DIST)\" \"$(cat $SRC_DATA)\" \"${SRC_DATA##*/ws/}\" > $OUT"],
    out = "result.txt",
    deps = {"dist": [":dist"]},
)
"#,
    );
    assert_eq!(
        output(&ws, "//reloc:consumer").await?,
        "lib data reloc/data.txt"
    );
    Ok(())
}

/// A relocated tool still works as the tool. Its consumer also gets the
/// `transitive` tools and environment of the target that made it, through a
/// second relocate too.
#[tokio::test]
async fn a_relocated_tool_keeps_its_transitive_tools_and_env() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r##"
target(name = "helper", driver = "bash", out = "helper",
       run = 'printf "#!/bin/sh\nprintf helped" > $OUT; chmod +x $OUT')
target(name = "tool", driver = "bash", out = "tool",
       run = r'''printf '#!/bin/sh\nhelper; printf %%s "-$GREETING"' > $OUT; chmod +x $OUT''',
       transitive = {"tools": [":helper"], "env": {"GREETING": "hello"}})
target(name = "moved", driver = "relocate", dep = ":tool", rename = "bin/moved")
target(name = "again", driver = "relocate", dep = ":moved", rename = "bin/again")
[
    target(name = "use_" + n, driver = "bash", run = [n + " > $OUT"], out = "out.txt", tools = [":" + n])
    for n in ["tool", "moved", "again"]
]
"##,
    );
    for n in ["tool", "moved", "again"] {
        let out = output(&ws, &format!("//reloc:use_{n}")).await?;
        assert_eq!(out, "helped-hello", "use_{n}");
    }
    Ok(())
}

/// A `transitive` on the forwarding target itself works as on any other target.
/// Its consumers get it in addition to what the deps hand down, through a second
/// forwarding target too.
#[tokio::test]
async fn a_forwarding_targets_own_transitive_reaches_its_consumers() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(name = "own", driver = "bash", run = "printf own > $OUT", out = "own.txt")
target(name = "dep", driver = "bash", run = "printf dep > $OUT", out = "dep.txt")
target(name = "lib", driver = "bash", run = "printf lib > $OUT", out = "lib.txt",
       transitive = {"deps": {"dep": [":dep"]}, "env": {"WHO": "lib", "FROM_LIB": "yes"}})
OWN = {"deps": {"own": [":own"]}, "env": {"WHO": "own"}}
target(name = "moved", driver = "relocate", dep = ":lib", prefix = "x", transitive = OWN)
target(name = "grouped", driver = "group", deps = [":lib"], transitive = OWN)
target(name = "again", driver = "group", deps = [":moved"])
[
    target(
        name = "use_" + n,
        driver = "bash",
        run = ['printf "%s %s %s %s" "$(cat $SRC_OWN)" "$(cat $SRC_DEP)" "$WHO" "$FROM_LIB" > $OUT'],
        out = "out.txt",
        deps = {"in": [":" + n]},
    )
    for n in ["moved", "grouped", "again"]
]
"#,
    );
    for n in ["moved", "grouped", "again"] {
        let out = output(&ws, &format!("//reloc:use_{n}")).await?;
        assert_eq!(out, "own dep own yes", "use_{n}");
    }
    Ok(())
}

/// A dep hands `:h` down unhashed, and the forwarding target's own `transitive`
/// lists `:h` hashed. `:h` must then be in the consumer's key. A BUILD file
/// cannot declare the unhashed one, but a provider can.
#[tokio::test]
async fn a_dep_handed_down_unhashed_does_not_hide_the_same_one_hashed() -> anyhow::Result<()> {
    use heph::htpkg::PkgBuf;
    use heph::htvalue::Value;
    use heph::pluginstatictarget::Target;
    use hplugin::driver::TargetAddr;
    use hplugin::driver::sandbox::{Dep, Sandbox};
    use std::collections::HashMap;

    let handing_down = |hash: bool| -> anyhow::Result<Sandbox> {
        let mut sandbox = Sandbox::default();
        sandbox.push_dep(Dep {
            r#ref: TargetAddr::parse("//p:h", &PkgBuf::from("p"))?,
            group: "h".to_string(),
            runtime: true,
            hash,
            id: "dep|h|0".to_string(),
            ..Default::default()
        });
        Ok(sandbox)
    };
    let bash = |name: &str, run: &str| Target {
        addr: format!("//p:{name}"),
        driver: "bash".to_string(),
        run: Some(run.to_string()),
        out: HashMap::from([(String::new(), vec![format!("{name}.txt")])]),
        ..Default::default()
    };
    let key = async |content: &str, own: bool| {
        let ws = Workspace::with_static(vec![
            bash("h", &format!("printf {content} > $OUT")),
            Target {
                transitive: handing_down(false)?,
                ..bash("lib", "printf lib > $OUT")
            },
            Target {
                addr: "//p:moved".to_string(),
                driver: "relocate".to_string(),
                raw_config: [("dep", ":lib"), ("prefix", "x")]
                    .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                    .into(),
                transitive: match own {
                    true => handing_down(true)?,
                    false => Sandbox::default(),
                },
                ..Default::default()
            },
            Target {
                deps: HashMap::from([("in".to_string(), vec![":moved".to_string()])]),
                ..bash("use", "cat $SRC_H > $OUT")
            },
        ])?;
        assert_eq!(output(&ws, "//p:use").await?, content);
        hashin(&ws, "//p:use").await
    };
    assert_eq!(key("one", false).await?, key("two", false).await?);
    assert_ne!(key("one", true).await?, key("two", true).await?);
    Ok(())
}

/// Two relocates of each other are refused. To collect what a dep hands down,
/// the engine builds the dep's def, so without the error the cycle would wait
/// forever.
#[tokio::test]
async fn relocates_in_a_cycle_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(name = "a", driver = "relocate", dep = ":b", prefix = "x")
target(name = "b", driver = "relocate", dep = ":a", prefix = "x")
target(name = "use", driver = "bash", run = "touch $OUT", out = "o", deps = [":a"])
"#,
    );
    for addr in ["//reloc:a", "//reloc:use"] {
        let err = tokio::time::timeout(std::time::Duration::from_secs(20), refusal(&ws, addr))
            .await
            .unwrap_or_else(|_| panic!("{addr} hung on the cycle"));
        assert!(err.contains("cyclic dependency"), "{addr}: {err}");
    }
    Ok(())
}

/// Inline dep filters (`//foo:bar[…]`) accept globs, not just exact paths.
#[tokio::test]
async fn inline_dep_filters_accept_globs() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(
    name = "bin",
    driver = "bash",
    run = "echo a > keep.so && echo b > drop.txt",
    out = ["keep.so", "drop.txt"],
)
target(
    name = "consumer",
    driver = "bash",
    # cwd is the sandbox's package dir, so the dep's files are alongside.
    run = "test ! -e drop.txt && cat keep.so > $OUT",
    out = "result.txt",
    deps = {"bin": ["//reloc:bin[**/*.so]"]},
)
"#,
    );

    let result = ws.run("//reloc:consumer").await?;
    assert!(
        common::artifact_string(&result).contains("a"),
        "glob filter should have exposed keep.so and hidden drop.txt"
    );
    Ok(())
}

/// An inline filter is a glob, but BUILD files that name an exact path must keep
/// working.
#[tokio::test]
async fn inline_dep_filters_still_accept_exact_paths() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r#"
target(
    name = "bin",
    driver = "bash",
    run = "echo a > keep.txt && echo b > drop.txt",
    out = ["keep.txt", "drop.txt"],
)
target(
    name = "consumer",
    driver = "bash",
    run = "test ! -e drop.txt && cat keep.txt > $OUT",
    out = "result.txt",
    deps = {"bin": ["//reloc:bin[reloc/keep.txt]"]},
)
"#,
    );

    let result = ws.run("//reloc:consumer").await?;
    assert!(common::artifact_string(&result).contains("a"));
    Ok(())
}

/// A relocate that emits one file is a tool, like the target that produced the
/// file. Its declared output is a glob, so the number of files is known only
/// after it has run. Linking must therefore not count the `FilePath`s of the
/// declaration.
#[tokio::test]
async fn a_relocate_of_one_file_is_a_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        PKG,
        r##"
target(
    name = "bin",
    driver = "bash",
    run = 'printf "#!/bin/sh\necho hello from tool\n" > tool && chmod +x tool; echo > notes',
    out = ["tool", "notes"],
)
target(name = "r_include", driver = "relocate", dep = ":bin", include = ["reloc/tool"])
target(name = "r_rename", driver = "relocate", dep = ":bin[reloc/tool]", rename = "tool2")
target(name = "r_prefix", driver = "relocate", dep = ":bin[reloc/tool]", prefix = "x")
[
    target(
        name = "use_" + n,
        driver = "bash",
        run = [cmd + " > $OUT"],
        out = "out.txt",
        tools = [":r_" + n],
    )
    for n, cmd in [("include", "tool"), ("rename", "tool2"), ("prefix", "tool")]
]
"##,
    );

    for n in ["include", "rename", "prefix"] {
        let result = ws.run(&format!("//reloc:use_{n}")).await?;
        assert_eq!(
            common::artifact_string(&result),
            "hello from tool\n",
            "use_{n}"
        );
    }
    Ok(())
}

/// The tool rule still holds once the count is known. A relocate that emits three
/// files is not one tool, and the run fails with an error that names it.
#[tokio::test]
async fn a_relocate_of_several_files_is_not_a_tool() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(name = "r", driver = "relocate", dep = ":bin", prefix = "x")
target(name = "use", driver = "bash", run = ["server > $OUT"], out = "out.txt", tools = [":r"])
"#,
    );
    let err = refusal(&ws, "//reloc:use").await;
    assert!(
        err.contains("//reloc:r") && err.contains("exactly 1 file, found 3"),
        "{err}"
    );
    Ok(())
}

/// A relocate over one output group of a dep (`:bin|x`) is keyed on that
/// selection. An edit to `bin`'s other group leaves its key and its consumer's
/// key unchanged. An edit to `x` moves both keys and reruns the consumer.
#[tokio::test]
async fn a_relocates_key_is_scoped_to_the_selected_output_group() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let runs = ws.dir.path().join("consumer-runs");
    ws.write_file("reloc/x.src", "x1");
    ws.write_file("reloc/y.src", "y1");
    ws.write_build_file(
        PKG,
        &format!(
            r#"
target(name = "bin", driver = "bash", out = {{"x": "out/x.txt", "y": "out/y.txt"}},
       deps = {{"x": [file("x.src")], "y": [file("y.src")]}},
       run = "mkdir -p out; cat $SRC_X > $OUT_X; cat $SRC_Y > $OUT_Y")
target(name = "dist", driver = "relocate", dep = "//reloc:bin|x",
       strip_prefix = "reloc/out", prefix = "lib")
target(name = "consumer", driver = "bash", out = "result.txt",
       deps = {{"dist": ["//reloc:dist"]}},
       run = "echo >> {runs}; cat $SRC_DIST > $OUT")
"#,
            runs = runs.display(),
        ),
    );
    let count = || std::fs::read_to_string(&runs).map_or(0, |s| s.lines().count());
    // A fresh engine per build, like one `heph run` each, sees the edited sources.
    let build = async || {
        let engine = ws.reopen()?;
        let rs = engine.new_state();
        let addr = parse_addr("//reloc:consumer")?;
        let r = std::sync::Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &addr,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await?;
        let out = common::artifact_string(&r);
        let consumer = engine.clone().meta(rs.clone(), &addr).await?.hashin;
        let dist = engine
            .clone()
            .meta(rs, &parse_addr("//reloc:dist")?)
            .await?
            .hashin;
        anyhow::Ok((out, consumer, dist))
    };

    let (out, first, dist_first) = build().await?;
    assert_eq!((out.as_str(), count()), ("x1", 1));

    // The consumer would stay cached because the relocated bytes are the same.
    // Only the relocate's own key shows that it is scoped to `x`.
    ws.write_file("reloc/y.src", "y2");
    let (_, second, dist_second) = build().await?;
    assert_eq!(dist_second, dist_first, "it selected x: y is off its key");
    assert_eq!(second, first);
    assert_eq!(count(), 1, "the consumer stays cached");

    ws.write_file("reloc/x.src", "x2");
    let (out, third, dist_third) = build().await?;
    assert_ne!(dist_third, dist_first, "x is keyed");
    assert_ne!(third, first);
    assert_eq!((out.as_str(), count()), ("x2", 2));
    Ok(())
}
