//! A consumer's key covers only what it can see of each hashed input: the
//! output groups it selected (every group when it named none) and the dep's
//! support files.
//!
//! Every test edits a source file between two invocations. Each invocation is a
//! fresh engine over the same on-disk cache, like two runs of `heph`. A test
//! reads the consumer's `hashin`, and a run counter that the consumer appends to
//! from inside its sandbox. "Cached" means that both the key and the count are
//! unchanged. Each such test also makes the edit that must rerun the consumer,
//! in the same setup, so it cannot pass because no edit was ever seen.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// `:a` has two output groups, `x` and `y`, each a copy of its own source
/// file, so an edit to one source moves exactly one group.
const DEP_A: &str = r#"
target(name = "a", driver = "bash", out = {"x": "x.txt", "y": "y.txt"},
       deps = {"x": [file("x.src")], "y": [file("y.src")]},
       run = "echo >> @RUNS@/a; cat $SRC_X > $OUT_X; cat $SRC_Y > $OUT_Y")
"#;

/// One build of a consumer: its artifact and the key that request used.
#[derive(Debug)]
pub(crate) struct Built {
    pub(crate) out: String,
    pub(crate) hashin: String,
}

/// A workspace whose BUILD files may use `@RUNS@`, the directory run counters
/// are appended to.
pub(crate) fn workspace(pkg: &str, build: &str) -> Workspace {
    let ws = Workspace::new();
    let runs = ws.dir.path().join("runs");
    std::fs::create_dir_all(&runs).expect("mkdir runs");
    ws.write_build_file(pkg, &build.replace("@RUNS@", &runs.display().to_string()));
    ws
}

/// Rewrite `pkg`'s BUILD file, `@RUNS@` substituted.
pub(crate) fn rewrite_build(ws: &Workspace, pkg: &str, build: &str) {
    let runs = ws.dir.path().join("runs");
    ws.write_build_file(pkg, &build.replace("@RUNS@", &runs.display().to_string()));
}

/// How many times the target counting into `name` has run.
pub(crate) fn runs(ws: &Workspace, name: &str) -> usize {
    std::fs::read_to_string(ws.dir.path().join("runs").join(name)).map_or(0, |s| s.lines().count())
}

/// Build `addrs` on one request of a fresh engine (the next `heph run`),
/// concurrently, and read each one's key from that request.
pub(crate) async fn build_all(ws: &Workspace, addrs: &[&str]) -> anyhow::Result<Vec<Built>> {
    let engine = ws.reopen()?;
    let rs = engine.new_state();
    let futs = addrs.iter().map(|a| {
        let (engine, rs) = (Arc::clone(&engine), Arc::clone(&rs));
        async move {
            let addr = parse_addr(a)?;
            let r = Arc::clone(&engine)
                .result_addr(
                    Arc::clone(&rs),
                    &addr,
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await?;
            let out = common::artifact_string(&r);
            drop(r);
            let hashin = Arc::clone(&engine).meta(rs, &addr).await?.hashin;
            anyhow::Ok(Built { out, hashin })
        }
    });
    let built = futures::future::try_join_all(futs).await?;
    common::drain(rs).await;
    Ok(built)
}

pub(crate) async fn build(ws: &Workspace, addr: &str) -> anyhow::Result<Built> {
    let mut built = build_all(ws, &[addr]).await?;
    built
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no build for {addr}"))
}

#[tokio::test]
async fn unselected_group_change_keeps_consumer_cached() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "c", driver = "bash", out = "c.txt", deps = [":a|x"],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!(first.out, "x1");
    assert_eq!((runs(&ws, "a"), runs(&ws, "c")), (1, 1));

    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to y reran :a");
    assert_eq!(
        second.hashin, first.hashin,
        "an unselected group's change must not move the key"
    );
    assert_eq!(runs(&ws, "c"), 1, "the consumer stays cached");

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin, "the selected group moved");
    assert_eq!((runs(&ws, "c"), third.out.as_str()), (2, "x2"));
    Ok(())
}

#[tokio::test]
async fn selected_group_change_reruns_consumer() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "c", driver = "bash", out = "c.txt", deps = [":a|x"],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;

    ws.write_file("p/x.src", "x2");
    let second = build(&ws, "//p:c").await?;
    assert_ne!(second.hashin, first.hashin);
    assert_eq!(runs(&ws, "c"), 2, "the consumer reran");
    assert_eq!(second.out, "x2", "and read the new bytes");
    Ok(())
}

/// A consumer naming no group keys every group: an edit to `y` reruns it,
/// while a consumer of `:a|x` in the same request stays cached.
#[tokio::test]
async fn unselected_dep_keys_all_groups() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "all", driver = "bash", out = "all.txt", deps = [":a"],
       run = "echo >> @RUNS@/all; echo all > $OUT")
target(name = "cx", driver = "bash", out = "cx.txt", deps = [":a|x"],
       run = "echo >> @RUNS@/cx; echo cx > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build_all(&ws, &["//p:all", "//p:cx"]).await?;

    ws.write_file("p/y.src", "y2");
    let second = build_all(&ws, &["//p:all", "//p:cx"]).await?;
    assert_ne!(second[0].hashin, first[0].hashin, "no `|group`: y is keyed");
    assert_eq!(runs(&ws, "all"), 2);
    assert_eq!(second[1].hashin, first[1].hashin, "`|x` does not key y");
    assert_eq!(runs(&ws, "cx"), 1);
    Ok(())
}

/// Support files reach the key of a consumer of any group, whether it stages
/// the dep (`deps`) or only hashes it (`hash_deps`).
#[tokio::test]
async fn support_file_change_reruns_group_consumer() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        r#"
target(name = "a", driver = "bash", out = {"x": "x.txt", "y": "y.txt"},
       support_files = ["s.txt"],
       deps = {"x": [file("x.src")], "y": [file("y.src")], "s": [file("s.src")]},
       run = "echo >> @RUNS@/a; cat $SRC_X > $OUT_X; cat $SRC_Y > $OUT_Y; cat $SRC_S > s.txt")
target(name = "d", driver = "bash", out = "d.txt", deps = [":a|x"],
       run = "echo >> @RUNS@/d; cat $SRC > $OUT")
target(name = "h", driver = "bash", out = "h.txt", hash_deps = [":a|x"],
       run = "echo >> @RUNS@/h; echo h > $OUT")
"#,
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    ws.write_file("p/s.src", "s1");
    let addrs = ["//p:d", "//p:h"];
    let first = build_all(&ws, &addrs).await?;

    // An unselected group: both stay cached.
    ws.write_file("p/y.src", "y2");
    let second = build_all(&ws, &addrs).await?;
    assert_eq!(runs(&ws, "a"), 2);
    assert_eq!(
        (
            second[0].hashin == first[0].hashin,
            second[1].hashin == first[1].hashin
        ),
        (true, true)
    );
    assert_eq!((runs(&ws, "d"), runs(&ws, "h")), (1, 1));

    // A support file: both rerun.
    ws.write_file("p/s.src", "s2");
    let third = build_all(&ws, &addrs).await?;
    assert_ne!(
        third[0].hashin, first[0].hashin,
        "deps consumer keys support"
    );
    assert_ne!(
        third[1].hashin, first[1].hashin,
        "hash_deps consumer keys support"
    );
    assert_eq!((runs(&ws, "d"), runs(&ws, "h")), (2, 2));
    Ok(())
}

/// Two consumers of different groups of one dep, resolved concurrently on one
/// request: each is keyed on its own group, whichever resolved the dep first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_consumers_key_their_own_groups() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "cx", driver = "bash", out = "cx.txt", deps = [":a|x"],
       run = "echo >> @RUNS@/cx; cat $SRC > $OUT")
target(name = "cy", driver = "bash", out = "cy.txt", deps = [":a|y"],
       run = "echo >> @RUNS@/cy; cat $SRC > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let addrs = ["//p:cx", "//p:cy"];
    let first = build_all(&ws, &addrs).await?;
    assert_eq!((first[0].out.as_str(), first[1].out.as_str()), ("x1", "y1"));
    assert_eq!(runs(&ws, "a"), 1, "one request ran :a once");

    ws.write_file("p/y.src", "y2");
    let second = build_all(&ws, &addrs).await?;
    assert_eq!(second[0].hashin, first[0].hashin, "cx does not key y");
    assert_ne!(second[1].hashin, first[1].hashin, "cy keys y");
    assert_eq!((runs(&ws, "cx"), runs(&ws, "cy")), (1, 2));

    ws.write_file("p/x.src", "x2");
    let third = build_all(&ws, &addrs).await?;
    assert_ne!(third[0].hashin, second[0].hashin, "cx keys x");
    assert_eq!(third[1].hashin, second[1].hashin, "cy does not key x");
    assert_eq!((runs(&ws, "cx"), runs(&ws, "cy")), (2, 2));
    Ok(())
}

#[tokio::test]
async fn hash_dep_group_scoped() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "h", driver = "bash", out = "h.txt", hash_deps = [":a|x"],
       run = "echo >> @RUNS@/h; echo h > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:h").await?;

    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:h").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to y reran :a");
    assert_eq!(second.hashin, first.hashin);
    assert_eq!(runs(&ws, "h"), 1);

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:h").await?;
    assert_ne!(third.hashin, first.hashin);
    assert_eq!(runs(&ws, "h"), 2);
    Ok(())
}

/// `tools = [":t|bin"]` keys only `bin`; `tools = [":t"]` on a tool with two
/// output groups keys both.
#[tokio::test]
async fn tool_group_scoped() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        r#"
target(name = "t", driver = "bash", out = {"bin": "bin/tool", "other": "bin/other"},
       deps = {"b": [file("b.src")], "o": [file("o.src")]},
       run = [
           "mkdir -p bin",
           "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC_B)\" > bin/tool",
           "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC_O)\" > bin/other",
           "chmod +x bin/tool bin/other",
       ])
target(name = "one", driver = "bash", out = "one.txt", tools = [":t|bin"],
       run = "echo >> @RUNS@/one; tool > $OUT")
target(name = "both", driver = "bash", out = "both.txt", tools = [":t"],
       run = "echo >> @RUNS@/both; { tool; other; } > $OUT")
"#,
    );
    ws.write_file("p/b.src", "b1");
    ws.write_file("p/o.src", "o1");
    let addrs = ["//p:one", "//p:both"];
    let first = build_all(&ws, &addrs).await?;
    assert_eq!(
        (first[0].out.as_str(), first[1].out.as_str()),
        ("b1\n", "b1\no1\n")
    );

    ws.write_file("p/o.src", "o2");
    let second = build_all(&ws, &addrs).await?;
    assert_eq!(
        second[0].hashin, first[0].hashin,
        "`|bin` does not key other"
    );
    assert_ne!(
        second[1].hashin, first[1].hashin,
        "a multi-output tool keys all its outputs"
    );
    assert_eq!((runs(&ws, "one"), runs(&ws, "both")), (1, 2));
    assert_eq!(second[1].out, "b1\no2\n");

    ws.write_file("p/b.src", "b2");
    let third = build_all(&ws, &addrs).await?;
    assert_ne!(third[0].hashin, second[0].hashin, "`|bin` keys bin");
    assert_eq!(third[0].out, "b2\n");
    assert_eq!((runs(&ws, "one"), runs(&ws, "both")), (2, 3));
    Ok(())
}

/// The key holds the filters, but it holds content per artifact. An edit to a
/// file of the selected group that the filter leaves out still reruns the
/// consumer: this over-hashing is accepted. The test uses `hash_deps` because
/// the exec driver leaves it out of the def hash, so only the record of the
/// input can move the key when the filter changes.
#[tokio::test]
async fn filters_bound_and_content_over_hashed() -> anyhow::Result<()> {
    let build_file = |filter: &str| {
        format!(
            r#"
target(name = "a", driver = "bash", out = {{"x": ["x1.txt", "x2.txt"], "y": "y.txt"}},
       deps = {{"x1": [file("x1.src")], "x2": [file("x2.src")], "y": [file("y.src")]}},
       run = "echo >> @RUNS@/a; cat $SRC_X1 > x1.txt; cat $SRC_X2 > x2.txt; cat $SRC_Y > $OUT_Y")
target(name = "h", driver = "bash", out = "h.txt", hash_deps = [":a|x[{filter}]"],
       run = "echo >> @RUNS@/h; echo h > $OUT")
"#
        )
    };
    let ws = workspace("p", &build_file("p/x1.txt"));
    ws.write_file("p/x1.src", "one");
    ws.write_file("p/x2.src", "two");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:h").await?;

    // Another group: cached.
    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:h").await?;
    assert_eq!(second.hashin, first.hashin);
    assert_eq!(runs(&ws, "h"), 1);

    // The selected group, outside the filter: over-hashed, so it reruns.
    ws.write_file("p/x2.src", "TWO");
    let third = build(&ws, "//p:h").await?;
    assert_ne!(third.hashin, second.hashin, "content is keyed per artifact");
    assert_eq!(runs(&ws, "h"), 2);

    // Only the filter changes: the key moves.
    rewrite_build(&ws, "p", &build_file("p/x2.txt"));
    let fourth = build(&ws, "//p:h").await?;
    assert_ne!(
        fourth.hashin, third.hashin,
        "the filter is bound into the key"
    );
    assert_eq!(runs(&ws, "a"), 3, "the BUILD edit did not rerun :a");
    Ok(())
}

/// A dep reaching the consumer through a merged `transitive` keeps its
/// `|group`.
#[tokio::test]
async fn transitive_input_group_scoped() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "lib", driver = "bash", out = "lib.txt", run = "echo lib > $OUT",
       transitive = {"deps": {"ax": [":a|x"]}})
target(name = "c", driver = "bash", out = "c.txt", deps = {"lib": [":lib"]},
       run = "echo >> @RUNS@/c; cat $SRC_AX > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!(first.out, "x1", "the transitive dep staged :a|x");

    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to y reran :a");
    assert_eq!(second.hashin, first.hashin);
    assert_eq!(runs(&ws, "c"), 1);

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin);
    assert_eq!((runs(&ws, "c"), third.out.as_str()), (2, "x2"));
    Ok(())
}

/// A transparent group's member selection reaches no def hash the consumer
/// folds, so only the record can move the key when it changes.
#[tokio::test]
async fn member_selection_change_moves_key() -> anyhow::Result<()> {
    let build_file = |member: &str| {
        format!(
            "{DEP_A}{}",
            r#"
target(name = "G", driver = "group", deps = [":a|@MEMBER@"])
target(name = "c", driver = "bash", out = "c.txt", deps = [":G"],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#
            .replace("@MEMBER@", member)
        )
    };
    let ws = workspace("p", &build_file("x"));
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!(first.out, "x1");
    let again = build(&ws, "//p:c").await?;
    assert_eq!(again.hashin, first.hashin, "nothing changed: same key");

    rewrite_build(&ws, "p", &build_file("y"));
    let second = build(&ws, "//p:c").await?;
    assert_ne!(second.hashin, first.hashin, "the member's selection moved");
    assert_eq!((runs(&ws, "c"), second.out.as_str()), (2, "y1"));
    Ok(())
}

/// Nested transparent groups keep each member's own selection: `G` holds `H`,
/// `H` holds `:a|x`, and an edit to `a`'s other group keeps the consumer
/// cached.
#[tokio::test]
async fn nested_group_member_selection_keyed() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "H", driver = "group", deps = [":a|x"])
target(name = "G", driver = "group", deps = [":H"])
target(name = "c", driver = "bash", out = "c.txt", deps = [":G"],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!(first.out, "x1");

    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to y reran :a");
    assert_eq!(second.hashin, first.hashin);
    assert_eq!(runs(&ws, "c"), 1);

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin);
    assert_eq!((runs(&ws, "c"), third.out.as_str()), (2, "x2"));
    Ok(())
}

/// An edit to a runtime dep does not rerun the consumer, because
/// `runtime_deps` are in no key. An edit to its hashed dep in the same setup
/// does.
#[tokio::test]
async fn runtime_dep_change_keeps_consumer_cached() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "r", driver = "bash", out = "r.txt", deps = [file("r.src")],
       run = "echo >> @RUNS@/r; cat $SRC > $OUT")
target(name = "c", driver = "bash", out = "c.txt", deps = [":a|x"], runtime_deps = [":r"],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    ws.write_file("p/r.src", "r1");
    let first = build(&ws, "//p:c").await?;

    ws.write_file("p/r.src", "r2");
    // The runtime dep's edit is real: building it directly sees it.
    assert_eq!(build(&ws, "//p:r").await?.out, "r2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(second.hashin, first.hashin, "a runtime dep is off the key");
    assert_eq!(runs(&ws, "c"), 1);

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin);
    assert_eq!(runs(&ws, "c"), 2);
    Ok(())
}

/// `${read://p:a|x}` reads `x` alone, and its key holds `x` alone: an edit to
/// `y` keeps the reader cached, an edit to `x` reruns it with the new value.
#[tokio::test]
async fn deferred_read_group_scoped() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "c", driver = "bash", out = "c.txt",
       run = "echo >> @RUNS@/c; printf '%s' '${read://p:a|x}' > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!((first.out.as_str(), runs(&ws, "c")), ("x1", 1));

    ws.write_file("p/y.src", "y2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to y reran :a");
    assert_eq!(second.hashin, first.hashin, "y is not read, so not keyed");
    assert_eq!(runs(&ws, "c"), 1, "the reader stays cached");

    ws.write_file("p/x.src", "x2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin, "the read group moved");
    assert_eq!((third.out.as_str(), runs(&ws, "c")), ("x2", 2));
    Ok(())
}

/// `${read://p:G}` over `group([":a|y"])` reads what the member selects, `y`
/// alone: one file, so a single value (reading `:a` whole would find two).
/// An edit to `x`, which the key does not hold, keeps the reader cached.
#[tokio::test]
async fn deferred_read_through_transparent_group_respects_member_selection() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "G", driver = "group", deps = [":a|y"])
target(name = "c", driver = "bash", out = "c.txt",
       run = "echo >> @RUNS@/c; printf '%s' '${read://p:G}' > $OUT")
"#
        ),
    );
    ws.write_file("p/x.src", "x1");
    ws.write_file("p/y.src", "y1");
    let first = build(&ws, "//p:c").await?;
    assert_eq!((first.out.as_str(), runs(&ws, "c")), ("y1", 1));

    ws.write_file("p/x.src", "x2");
    let second = build(&ws, "//p:c").await?;
    assert_eq!(runs(&ws, "a"), 2, "the edit to x reran :a");
    assert_eq!(second.hashin, first.hashin, "x is not read, so not keyed");
    assert_eq!(runs(&ws, "c"), 1, "the reader stays cached");

    ws.write_file("p/y.src", "y2");
    let third = build(&ws, "//p:c").await?;
    assert_ne!(third.hashin, first.hashin, "the member's group moved");
    assert_eq!((third.out.as_str(), runs(&ws, "c")), ("y2", 2));
    Ok(())
}
