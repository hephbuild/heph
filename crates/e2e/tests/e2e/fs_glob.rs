//! A `glob()` dep's cache key must cover *which path* holds *which bytes*.
//!
//! A consumer's `hashin` covers its def hash and the sorted hashouts of its
//! input artifacts. It has no artifact names and no paths. A glob addr has only
//! the pattern, so the path of a matched file can reach the key only through
//! the hashout of its glob entry. If that hashout covered only the content, the
//! sorted hashouts would stay the same when a file is renamed, or when two
//! files swap their contents. The consumer would then serve a result for a tree
//! that does not exist any more.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use hbuiltins::pluginfs::holds_request;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;

/// A target that prints every globbed file's name next to its bytes, so its
/// output changes exactly when the (path → bytes) mapping does.
const LISTING_BUILD: &str = r#"
target(
    name = "t",
    driver = "bash",
    deps = {"src": [glob("src/*.txt")]},
    out = "out.txt",
    run = 'for f in $SRC_SRC; do echo "$(basename $f)=$(cat $f)"; done | sort > $OUT',
)
"#;

/// Run `//pkg:t` as the *next* `heph` invocation would: with a fresh engine
/// over the same on-disk cache, so nothing stays in memory from before.
async fn run_fresh(ws: &Workspace) -> anyhow::Result<String> {
    let engine = ws.reopen()?;
    let rs = engine.new_state();
    let addr = parse_addr("//pkg:t")?;
    let res = engine
        .clone()
        .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
        .await?;
    Ok(common::artifact_string(&res))
}

/// A globbed file that is renamed and keeps its bytes must re-run the consumer.
/// A real example is `a_linux.go` → `a_darwin.go` under `*.go`: the bytes are
/// the same, but the meaning is different.
#[tokio::test]
async fn renaming_a_globbed_file_reruns_the_consumer() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("pkg/src/a.txt", "one");
    ws.write_file("pkg/src/b.txt", "two");
    ws.write_build_file("pkg", LISTING_BUILD);

    let first = run_fresh(&ws).await?;
    assert_eq!(first, "a.txt=one\nb.txt=two\n");

    let src = common::root(&ws).join("pkg/src");
    std::fs::rename(src.join("a.txt"), src.join("c.txt"))?;

    let second = run_fresh(&ws).await?;
    assert_eq!(
        second, "b.txt=two\nc.txt=one\n",
        "a renamed glob entry must move the consumer's cache key"
    );
    Ok(())
}

/// When two globbed files swap their contents, the set of content hashes stays
/// the same. The consumer must still re-run.
#[tokio::test]
async fn swapping_two_globbed_files_contents_reruns_the_consumer() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // The lengths differ, so the walker, which compares stats, sees each
    // rewrite even if the mtime does not change.
    ws.write_file("pkg/src/a.txt", "one");
    ws.write_file("pkg/src/b.txt", "three");
    ws.write_build_file("pkg", LISTING_BUILD);

    let first = run_fresh(&ws).await?;
    assert_eq!(first, "a.txt=one\nb.txt=three\n");

    ws.write_file("pkg/src/a.txt", "three");
    ws.write_file("pkg/src/b.txt", "one");

    let second = run_fresh(&ws).await?;
    assert_eq!(
        second, "a.txt=three\nb.txt=one\n",
        "swapped glob entry contents must move the consumer's cache key"
    );
    Ok(())
}

/// The go provider's source glob, through the real engine. It is rooted at the
/// package (`<pkg>/**/*`) and excludes `.go` and module files. The fs driver
/// compiles only the part after the literal prefix, and matches it against the
/// path without that prefix. This split must not change the result. A sibling
/// with a similar name (`pkgx`), a directory with the same name deeper in the
/// tree (`other/pkg`) and excluded files stay out. Nested files stay in.
#[tokio::test]
async fn package_rooted_glob_sources_exactly_its_own_tree() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("pkg/a.txt", "a");
    ws.write_file("pkg/sub/deep/b.txt", "b");
    ws.write_file("pkg/inner/e.txt", "e");
    ws.write_file("pkg/x.go", "package x");
    ws.write_file("pkg/go.mod", "module x");
    ws.write_file("pkgx/c.txt", "c");
    ws.write_file("other/pkg/d.txt", "d");
    ws.write_build_file(
        "pkg",
        r#"
target(
    name = "t",
    driver = "bash",
    deps = {"src": [glob("**/*", exclude = ["**/*.go", "**/go.mod", "**/go.sum", "BUILD"])]},
    out = "out.txt",
    run = 'for f in $SRC_SRC; do echo "${f##*/pkg/}"; done | sort > $OUT',
)
"#,
    );

    let res = ws.run("//pkg:t").await?;
    assert_eq!(
        common::artifact_string(&res),
        "a.txt\ninner/e.txt\nsub/deep/b.txt\n",
        "a package-rooted glob must source exactly its own tree, minus its excludes"
    );
    Ok(())
}

/// Waits up to 10s for `cond`. A request's data is dropped once the last task
/// that uses it ends, which can be after the `drop` of its root handles.
async fn eventually(cond: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !cond() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    true
}

/// The fs plugin memoizes a request's glob walks and compiled excludes under
/// the request's id, in process-wide caches. When a request ends, the engine
/// must call `pluginfs::forget_request` with the id that the driver used as the
/// key. That drops the entries of this request only: a request that is still
/// alive on the same engine keeps its memoized walk.
#[tokio::test]
async fn an_ended_request_drops_its_glob_memos_and_a_live_one_keeps_them() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("pkg/src/a.txt", "one");
    ws.write_file("pkg/src/b.tmp", "skipped");
    ws.write_build_file(
        "pkg",
        r#"
target(
    name = "t",
    driver = "bash",
    deps = {"src": [glob("src/*", exclude = ["src/*.tmp"])]},
    out = "out.txt",
    run = 'for f in $SRC_SRC; do basename $f; done | sort > $OUT',
)
"#,
    );
    let engine = ws.reopen()?;
    let addr = parse_addr("//pkg:t")?;

    let ended = engine.new_state();
    let ended_id = ended.request_id().clone();
    let res = engine
        .clone()
        .result_addr(
            ended.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert_eq!(common::artifact_string(&res), "a.txt\n");
    assert!(
        holds_request(&ended_id),
        "the glob run memoized its walk under the request's id"
    );

    let live = engine.new_state();
    let live_id = live.request_id().clone();
    let live_res = engine
        .clone()
        .result_addr(
            live.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert_eq!(common::artifact_string(&live_res), "a.txt\n");
    assert!(holds_request(&live_id));

    drop(res);
    drop(ended);
    assert!(
        eventually(|| !holds_request(&ended_id)).await,
        "an ended request's glob memos must be dropped"
    );
    assert!(
        holds_request(&live_id),
        "a live request keeps its memoized walk when another request ends"
    );

    drop(live_res);
    drop(live);
    assert!(
        eventually(|| !holds_request(&live_id)).await,
        "the second request's memos go when it ends too"
    );
    Ok(())
}
