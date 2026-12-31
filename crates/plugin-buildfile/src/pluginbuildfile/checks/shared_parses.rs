//! Walks that share their parses ([`ParsedLoads`]): a file is parsed once
//! however many packages load it, and a walk still sees the tree as it is.

use super::loads::ParsedLoads;
use super::test_ws::{chain, walk, walk_with, ws};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::atomic::Ordering;

fn parses(parsed: &ParsedLoads) -> usize {
    parsed.parses.load(Ordering::Relaxed)
}

/// The files `pkg`'s walk reaches, with the parses shared through `parsed`.
fn reached(parsed: &ParsedLoads, root: &Path, pkg: &str) -> Vec<String> {
    walk_with(parsed, root, pkg)
        .expect("walk")
        .inputs()
        .map(str::to_string)
        .collect()
}

/// Write `content` in place and put the old mtime back, until the ctime of the
/// file changes. A user edits a file well after it was last read, so the clock
/// of the kernel has ticked by then. Outside this test, the two seconds before
/// a file is settled make sure of that.
fn edit(path: &Path, content: &str) {
    let before = std::fs::metadata(path).expect("stat");
    let ctime = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec());
    while ctime(&std::fs::metadata(path).expect("stat")) == ctime(&before) {
        std::fs::write(path, content).expect("edit");
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(before.modified()?))
            .expect("put the mtime back");
    }
}

/// `a` loads `lib/defs.star`, which loads `lib/x.star`; an edit can switch it
/// to `lib/y.star` without changing its size.
fn chain_ws() -> tempfile::TempDir {
    ws(&[
        ("a/BUILD", "load(\"//lib/defs.star\", \"X\")\n"),
        ("lib/defs.star", "load(\"./x.star\", \"X\")\n"),
        ("lib/x.star", "X = 1\n"),
        ("lib/y.star", "X = 2\n"),
    ])
}

#[test]
fn a_shared_file_is_parsed_once() {
    let build = "load(\"//lib\", \"X\")\n";
    let tmp = ws(&[
        ("lib/BUILD", "X = 1\n"),
        ("a/BUILD", build),
        ("b/BUILD", build),
        ("c/BUILD", build),
    ]);
    let parsed = ParsedLoads::settled();
    for pkg in ["a", "b", "c"] {
        for _check in 0..3 {
            assert_eq!(
                reached(&parsed, tmp.path(), pkg),
                [format!("{pkg}/BUILD"), "lib/BUILD".to_string()]
            );
        }
    }
    assert_eq!(parses(&parsed), 4, "each of the four files once");
}

#[test]
fn an_edit_between_two_walks_is_seen() {
    let tmp = chain_ws();
    let defs = tmp.path().join("lib/defs.star");
    let parsed = ParsedLoads::settled();
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "lib/defs.star", "lib/x.star"]
    );
    // The same size and mtime.
    edit(&defs, "load(\"./y.star\", \"X\")\n");
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "lib/defs.star", "lib/y.star"]
    );
    edit(&defs, "X = 3\n");
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "lib/defs.star"]
    );
}

/// File times may not tell apart two edits right after each other. A walk still
/// sees both, because the parse of a file that recent is not shared.
#[test]
fn edits_within_one_clock_tick_are_seen() {
    let tmp = chain_ws();
    let parsed = ParsedLoads::default();
    for _edit in 0..50 {
        for to in ["x", "y"] {
            let src = format!("load(\"./{to}.star\", \"X\")\n");
            std::fs::write(tmp.path().join("lib/defs.star"), src).expect("edit");
            let files = reached(&parsed, tmp.path(), "a");
            assert_eq!(files.last(), Some(&format!("lib/{to}.star")));
        }
    }
}

#[test]
fn a_symlink_that_leads_elsewhere_is_seen() {
    let tmp = ws(&[
        ("a/BUILD", "load(\"./link.star\", \"X\")\n"),
        ("lib/one.star", "load(\"//lib/x.star\", \"X\")\n"),
        ("lib/two.star", "load(\"//lib/y.star\", \"X\")\n"),
        ("lib/x.star", "X = 1\n"),
        ("lib/y.star", "X = 2\n"),
    ]);
    let link = tmp.path().join("a/link.star");
    let parsed = ParsedLoads::settled();
    std::os::unix::fs::symlink("../lib/one.star", &link).expect("symlink");
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "a/link.star", "lib/x.star"]
    );
    std::fs::remove_file(&link).expect("unlink");
    std::os::unix::fs::symlink("../lib/two.star", &link).expect("symlink");
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "a/link.star", "lib/y.star"]
    );
}

#[test]
fn a_parse_error_is_raised_every_time_until_it_is_fixed() {
    let tmp = chain_ws();
    let defs = tmp.path().join("lib/defs.star");
    let parsed = ParsedLoads::settled();
    reached(&parsed, tmp.path(), "a");

    edit(&defs, "def (\n");
    let alone = chain(&walk(tmp.path(), "a").expect_err("does not parse"));
    assert!(alone.contains("lib/defs.star:1:"), "{alone}");
    for _walk in 0..2 {
        let err = walk_with(&parsed, tmp.path(), "a").expect_err("does not parse");
        assert_eq!(chain(&err), alone);
    }

    edit(&defs, "load(\"./y.star\", \"X\")\n");
    assert_eq!(
        reached(&parsed, tmp.path(), "a"),
        ["a/BUILD", "lib/defs.star", "lib/y.star"]
    );
}

/// A file load, a directory load, a diamond and a cycle, each walked alone,
/// then with the parses of all the others, then from many threads at once.
#[test]
fn a_walk_is_the_same_however_much_was_parsed_before() {
    let tmp = ws(&[
        ("file/BUILD", "load(\"//lib/defs.star\", \"D\")\n"),
        // The same file twice, under two spellings, and a directory.
        (
            "dir/BUILD",
            "load(\"//lib\", \"L\")\nload(\"//lib/defs.star\", \"D\")\nload(\"../lib/defs.star\", \"D\")\n",
        ),
        (
            "diamond/BUILD",
            "load(\"//lib/left.star\", \"D\")\nload(\"//lib/right.star\", \"D\")\n",
        ),
        ("cycle/BUILD", "load(\"./one.star\", \"X\")\n"),
        ("cycle/one.star", "load(\"./two.star\", \"X\")\n"),
        ("cycle/two.star", "load(\"./one.star\", \"X\")\n"),
        ("lib/BUILD", "load(\"./defs.star\", \"D\")\nL = 1\n"),
        ("lib/extra.BUILD", "E = 1\n"),
        ("lib/defs.star", "D = 1\n"),
        ("lib/left.star", "load(\"./defs.star\", \"D\")\n"),
        ("lib/right.star", "load(\"./defs.star\", \"D\")\n"),
    ]);
    let pkgs = ["file", "dir", "diamond", "cycle", "lib"];
    let outcome =
        |parsed: &ParsedLoads, pkg: &str| walk_with(parsed, tmp.path(), pkg).map_err(|e| chain(&e));
    let alone = pkgs.map(|pkg| outcome(&ParsedLoads::settled(), pkg));
    let cycle = alone[3].as_ref().expect_err("cycle");
    assert!(
        cycle.contains("load() cycle detected at cycle/one.star"),
        "{cycle}"
    );
    assert_eq!(alone.iter().filter(|w| w.is_ok()).count(), 4);

    let warm = ParsedLoads::settled();
    for _round in 0..2 {
        assert_eq!(pkgs.map(|pkg| outcome(&warm, pkg)), alone);
    }
    assert_eq!(parses(&warm), 11, "each of the eleven files once");

    let shared = ParsedLoads::settled();
    std::thread::scope(|s| {
        for _thread in 0..8 {
            s.spawn(|| assert_eq!(pkgs.map(|pkg| outcome(&shared, pkg)), alone));
        }
    });
}
