//! A key binds which content a target reads where (its inputs' `origin_id`s),
//! and never the address of what produced it (`docs/CACHE_KEYS.md`).
//!
//! Two halves, for own deps, group members, tools and merged `transitive`
//! inputs alike:
//!
//! - Inputs that trade places move the key and the output.
//! - A rename or a reorder that gives the run the same files in the same places
//!   moves neither, because `$SRC` lists the files of a name by path.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::group_scoped_keys::{build, build_all, rewrite_build, workspace};
use anyhow::Context as _;

/// Build `//p:use` of `before`, then of `after`, in one workspace: the output
/// and the key of each.
async fn both(before: &str, after: &str) -> anyhow::Result<[(String, String); 2]> {
    both_beside(&[], before, after).await
}

/// [`both`], in a workspace that also holds the `(package, BUILD)` pairs of
/// `beside`, the same for the two builds.
async fn both_beside(
    beside: &[(&str, &str)],
    before: &str,
    after: &str,
) -> anyhow::Result<[(String, String); 2]> {
    let ws = workspace("p", before);
    for (pkg, build) in beside {
        rewrite_build(&ws, pkg, build);
    }
    let first = build(&ws, "//p:use").await?;
    rewrite_build(&ws, "p", after);
    let second = build(&ws, "//p:use").await?;
    Ok([(first.out, first.hashin), (second.out, second.hashin)])
}

/// `after` is another build: it gives `want`, under a key of its own.
async fn assert_moves(before: &str, after: &str, want: [&str; 2]) -> anyhow::Result<()> {
    let [first, second] = both(before, after).await?;
    assert_eq!([first.0.as_str(), second.0.as_str()], want);
    assert_ne!(first.1, second.1, "the key must move");
    Ok(())
}

/// `after` is the same build: it gives `want` too, under the same key.
async fn assert_stays(before: &str, after: &str, want: &str) -> anyhow::Result<()> {
    let [first, second] = both(before, after).await?;
    assert_eq!([first.0.as_str(), second.0.as_str()], [want, want]);
    assert_eq!(first.1, second.1, "the key must stay");
    Ok(())
}

/// A target `name` writing `text` to `text.txt`.
fn leaf(name: &str, text: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"{text}.txt\", \
         run = \"printf {text} > $OUT\")\n"
    )
}

/// A bash `use` with the given arguments.
fn using(args: &str, run: &str) -> String {
    format!("target(name = \"use\", driver = \"bash\", out = \"o.out\", {args}, run = \"{run}\")\n")
}

const CAT_ONE_TWO: &str = "cat $SRC_ONE $SRC_TWO > $OUT";

#[tokio::test]
async fn groups_trading_members_move_the_key() -> anyhow::Result<()> {
    let text = |x: &str, y: &str| {
        [
            leaf("l", "l"),
            leaf("r", "r"),
            format!("target(name = \"X\", driver = \"group\", deps = [\":{x}\"])\n"),
            format!("target(name = \"Y\", driver = \"group\", deps = [\":{y}\"])\n"),
            using("deps = {\"one\": [\":X\"], \"two\": [\":Y\"]}", CAT_ONE_TWO),
        ]
        .concat()
    };
    assert_moves(&text("l", "r"), &text("r", "l"), ["lr", "rl"]).await
}

/// `:l` and `:r` trade their whole output, file name included: the consumer's
/// def does not change at all.
#[tokio::test]
async fn deps_trading_outputs_move_the_key() -> anyhow::Result<()> {
    let text = |l: &str, r: &str| {
        [
            leaf("l", l),
            leaf("r", r),
            using("deps = {\"one\": [\":l\"], \"two\": [\":r\"]}", CAT_ONE_TWO),
        ]
        .concat()
    };
    assert_moves(&text("l", "r"), &text("r", "l"), ["lr", "rl"]).await
}

#[tokio::test]
async fn transitive_deps_trading_outputs_move_the_key() -> anyhow::Result<()> {
    let text = |l: &str, r: &str| {
        [
            leaf("l", l),
            leaf("r", r),
            "target(name = \"t\", driver = \"bash\", out = \"t.txt\", run = \"printf t > $OUT\", \
             transitive = {\"deps\": {\"one\": [\":l\"], \"two\": [\":r\"]}})\n"
                .to_owned(),
            using("deps = {\"t\": [\":t\"]}", CAT_ONE_TWO),
        ]
        .concat()
    };
    assert_moves(&text("l", "r"), &text("r", "l"), ["lr", "rl"]).await
}

/// Two `${read://}` producers that trade contents: the command text names
/// both and does not change.
#[tokio::test]
async fn read_producers_trading_outputs_move_the_key() -> anyhow::Result<()> {
    let text = |l: &str, r: &str| {
        [
            leaf("l", l),
            leaf("r", r),
            "target(name = \"use\", driver = \"exec\", out = \"o.out\", \
             run = [\"sh\", \"-c\", \"printf %s '${read://p:l}${read://p:r}' > o.out\"])\n"
                .to_owned(),
        ]
        .concat()
    };
    assert_moves(&text("l", "r"), &text("r", "l"), ["lr", "rl"]).await
}

/// One group read twice, by the names it gives its deps: the two references
/// share an address, and only their selection tells them apart.
#[tokio::test]
async fn selections_of_one_group_trading_members_move_the_key() -> anyhow::Result<()> {
    for run in [
        "\"cat $0 $1 > o.out\", \"${src://p:G|x}\", \"${src://p:G|y}\"",
        "\"printf %s '${read://p:G|x}${read://p:G|y}' > o.out\"",
    ] {
        let text = |x: &str, y: &str| {
            [
                leaf("l", "l"),
                leaf("r", "r"),
                format!(
                    "target(name = \"G\", driver = \"group\", \
                     deps = {{\"x\": [\":{x}\"], \"y\": [\":{y}\"]}})\n"
                ),
                format!(
                    "target(name = \"use\", driver = \"exec\", out = \"o.out\", \
                     run = [\"sh\", \"-c\", {run}])\n"
                ),
            ]
            .concat()
        };
        assert_moves(&text("l", "r"), &text("r", "l"), ["lr", "rl"])
            .await
            .with_context(|| run.to_owned())?;
    }
    Ok(())
}

/// Every place that names a target is an input of its own. The target is built
/// once for all of them, and each reads its file.
#[tokio::test]
async fn a_target_of_three_places_is_built_once() -> anyhow::Result<()> {
    let count = tempfile::tempdir()?;
    let count = count.path().join("builds");
    let text = format!(
        "target(name = \"l\", driver = \"bash\", out = \"l.txt\", \
         run = \"printf l > $OUT; echo built >> '{}'\")\n\
         target(name = \"use\", driver = \"exec\", out = \"o.out\", deps = [\":l\"], \
         env = {{\"V\": \"${{src://p:l}}\"}}, \
         run = [\"sh\", \"-c\", \"cat $V $0 $SRC > o.out\", \"${{src://p:l}}\"])\n",
        count.display()
    );
    let built = build(&workspace("p", &text), "//p:use").await?;
    assert_eq!(built.out, "lll");
    assert_eq!(std::fs::read_to_string(count)?, "built\n");
    Ok(())
}

#[tokio::test]
async fn renaming_a_dep_keeps_the_key() -> anyhow::Result<()> {
    let text = |name: &str| {
        [
            leaf(name, "l"),
            using(&format!("deps = [\":{name}\"]"), "cat $SRC > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("a"), &text("renamed"), "l").await
}

#[tokio::test]
async fn renaming_a_group_or_its_member_keeps_the_key() -> anyhow::Result<()> {
    let text = |group: &str, member: &str| {
        [
            leaf(member, "l"),
            format!("target(name = \"{group}\", driver = \"group\", deps = [\":{member}\"])\n"),
            using(&format!("deps = [\":{group}\"]"), "cat $SRC > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("G", "a"), &text("H", "renamed"), "l").await
}

#[tokio::test]
async fn renaming_a_tool_keeps_the_key() -> anyhow::Result<()> {
    let text = |name: &str| {
        [
            format!(
                "target(name = \"{name}\", driver = \"bash\", out = \"say\", \
                 run = \"printf '#!/bin/sh\\\\nprintf hi' > $OUT; chmod +x $OUT\")\n"
            ),
            using(&format!("tools = [\":{name}\"]"), "say > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("a"), &text("renamed"), "hi").await
}

/// Both the dep merged from a `transitive` and the target declaring it: the
/// merged input's id holds the address of neither.
#[tokio::test]
async fn renaming_a_transitive_or_its_declarer_keeps_the_key() -> anyhow::Result<()> {
    let text = |declarer: &str, name: &str| {
        [
            leaf(name, "l"),
            format!(
                "target(name = \"{declarer}\", driver = \"bash\", out = \"t.txt\", \
                 run = \"printf t > $OUT\", transitive = {{\"deps\": {{\"one\": [\":{name}\"]}}}})\n"
            ),
            using(
                &format!("deps = {{\"t\": [\":{declarer}\"]}}"),
                "cat $SRC_ONE $SRC_T > $OUT",
            ),
        ]
        .concat()
    };
    assert_stays(&text("t", "a"), &text("renamed_t", "renamed"), "lt").await
}

/// The run is shown nothing of a `hash_deps` group, so its name is in no key,
/// nor is its being in `read_only_deps`.
#[tokio::test]
async fn renaming_a_hash_only_group_keeps_the_key() -> anyhow::Result<()> {
    let own = |group: &str, more: &str| {
        [
            leaf("a", "l"),
            using(
                &format!("hash_deps = {{\"{group}\": [\":a\"]}}{more}"),
                "printf o > $OUT",
            ),
        ]
        .concat()
    };
    assert_stays(&own("one", ""), &own("two", ""), "o").await?;
    let read_only = ", read_only_deps = [\"one\"]";
    assert_stays(&own("one", ""), &own("one", read_only), "o").await
}

/// Two hash-only inputs of one id and one target. What is under the names
/// still moves the key.
#[tokio::test]
async fn two_hash_only_groups_may_name_one_target() -> anyhow::Result<()> {
    let text = |text: &str| {
        [
            leaf("a", text),
            using(
                "hash_deps = {\"one\": [\":a\"], \"two\": [\":a\"]}",
                "printf o > $OUT",
            ),
        ]
        .concat()
    };
    assert_moves(&text("l"), &text("m"), ["o", "o"]).await
}

/// The basenames of `$SRC`, then of the lines of `$LIST_SRC`.
const NAMES: &str = "for f in $SRC; do printf '%s ' ${f##*/}; done > $OUT; printf '| ' >> $OUT; \
     while read -r f; do printf '%s ' ${f##*/}; done < $LIST_SRC >> $OUT";

#[tokio::test]
async fn reordering_a_dep_list_keeps_src_and_the_key() -> anyhow::Result<()> {
    let text = |deps: &str| {
        [
            leaf("z", "1"),
            leaf("a", "2"),
            using(&format!("deps = [{deps}]"), NAMES),
        ]
        .concat()
    };
    assert_stays(
        &text("\":z\", \":a\""),
        &text("\":a\", \":z\""),
        "1.txt 2.txt | 1.txt 2.txt ",
    )
    .await
}

/// Two own deps and two merged from a `transitive`, all under one name: `$SRC`
/// and `$LIST_SRC` list each file once. The key separates the target's own
/// inputs from the merged ones. An own and a merged input that trade contents
/// move the key, although the run is shown the same files.
#[tokio::test]
async fn own_and_transitive_deps_of_one_name_are_told_apart() -> anyhow::Result<()> {
    let text = |own: &str, merged: &str| {
        [
            leaf("own_a", own),
            leaf("own_b", "2"),
            leaf("merged_a", merged),
            leaf("merged_b", "4"),
            "target(name = \"t\", driver = \"bash\", out = \"t.txt\", run = \"printf t > $OUT\", \
             transitive = {\"deps\": [\":merged_a\", \":merged_b\"]})\n"
                .to_owned(),
            using(
                "deps = {\"\": [\":own_a\", \":own_b\"], \"t\": [\":t\"]}",
                NAMES,
            ),
        ]
        .concat()
    };
    let same = "1.txt 2.txt 3.txt 4.txt | 1.txt 2.txt 3.txt 4.txt ";
    assert_moves(&text("1", "3"), &text("3", "1"), [same, same]).await
}

/// A dep that declares the same outputs and support files in another order gives
/// the same files, so its consumers keep their key.
#[tokio::test]
async fn reordering_the_outputs_a_dep_declares_keeps_the_key() -> anyhow::Result<()> {
    let text = |out: &str, support: &str| {
        format!(
            "target(name = \"dep\", driver = \"bash\", out = [{out}], support_files = [{support}], \
             run = \"printf 1 > s1; printf 2 > s2; printf 3 > h1; printf 4 > h2\")\n{}",
            using("deps = [\":dep\"]", "cat $SRC > $OUT")
        )
    };
    let before = text("\"s2\", \"s1\"", "\"h2\", \"h1\"");
    assert_stays(&before, &text("\"s1\", \"s2\"", "\"h1\", \"h2\""), "12").await
}

/// `$SRC` lists the files of a name by path: across a dep's two outputs, a
/// nested group's members and an own dep, whatever order each is listed in.
#[tokio::test]
async fn reordering_members_keeps_src_and_the_key() -> anyhow::Result<()> {
    let text = |g: &str, h: &str, own: &str| {
        [
            leaf("one", "c"),
            leaf("two", "B"),
            "target(name = \"multi\", driver = \"bash\", out = {\"x\": \"d.txt\", \"y\": \"a.txt\"}, \
             run = \"printf d > $OUT_X; printf a > $OUT_Y\")\n"
                .to_owned(),
            format!("target(name = \"H\", driver = \"group\", deps = [{h}])\n"),
            format!("target(name = \"G\", driver = \"group\", deps = [{g}])\n"),
            leaf("own", "bb"),
            using(&format!("deps = [{own}]"), NAMES),
        ]
        .concat()
    };
    // Bytewise, so the capital comes first on every platform.
    let sorted = "B.txt a.txt bb.txt c.txt d.txt ";
    assert_stays(
        &text(
            "\":one\", \":H\"",
            "\":multi\", \":two\"",
            "\":own\", \":G\"",
        ),
        &text(
            "\":H\", \":one\"",
            "\":two\", \":multi\"",
            "\":G\", \":own\"",
        ),
        &format!("{sorted}| {sorted}"),
    )
    .await
}

/// A target `name` whose output `<name>/say` is a tool printing `name`.
fn say(name: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"{name}/say\", \
         run = \"printf '#!/bin/sh\\\\nprintf {name}' > $OUT; chmod +x $OUT\")\n"
    )
}

/// Two tools of one group with one file name: the one with the smaller path
/// is on `PATH`, whatever the order they are listed in.
#[tokio::test]
async fn tools_sharing_a_name_resolve_the_same_in_any_order() -> anyhow::Result<()> {
    let text = |tools: &str| {
        [
            say("y"),
            say("x"),
            using(&format!("tools = [{tools}]"), "say > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("\":y\", \":x\""), &text("\":x\", \":y\""), "x").await
}

/// The target's own tool is on `PATH`, and first in `$TOOL`, whatever a dep
/// hands down in `transitive.tools` under the same file name: in both orders
/// of the two addresses.
#[tokio::test]
async fn an_own_tool_wins_over_an_inherited_one_of_its_name() {
    for (own, inherited) in [("a", "z"), ("z", "a")] {
        let text = [
            say("a"),
            say("z"),
            format!(
                "target(name = \"t\", driver = \"bash\", out = \"t.txt\", \
                 run = \"printf t > $OUT\", transitive = {{\"tools\": [\":{inherited}\"]}})\n"
            ),
            using(
                &format!("deps = [\":t\"], tools = [\":{own}\"]"),
                "say > $OUT; printf ' ' >> $OUT; $TOOL >> $OUT",
            ),
        ]
        .concat();
        let ws = workspace("p", &text);
        let built = build(&ws, "//p:use").await.expect("build :use");
        assert_eq!(built.out, format!("{own} {own}"));
    }
}

/// The members of a group handed down in a dep's `transitive.deps`: the
/// consumer's `$SRC_ONE` lists them by path, so their order is not in its key.
#[tokio::test]
async fn reordering_a_transitive_groups_members_keeps_src_and_the_key() -> anyhow::Result<()> {
    let text = |members: &str| {
        [
            leaf("z", "1"),
            leaf("a", "2"),
            format!("target(name = \"G\", driver = \"group\", deps = [{members}])\n"),
            "target(name = \"t\", driver = \"bash\", out = \"t.txt\", run = \"printf t > $OUT\", \
             transitive = {\"deps\": {\"one\": [\":G\"]}})\n"
                .to_owned(),
            using(
                "deps = {\"t\": [\":t\"]}",
                "for f in $SRC_ONE; do printf '%s ' ${f##*/}; done > $OUT",
            ),
        ]
        .concat()
    };
    // Unsorted first: that is the build that runs.
    assert_stays(
        &text("\":a\", \":z\""),
        &text("\":z\", \":a\""),
        "1.txt 2.txt ",
    )
    .await
}

/// The same for `transitive.tools`: of two tools with one file name, the one
/// with the smaller path is on the consumer's `PATH`.
#[tokio::test]
async fn reordering_a_transitive_groups_tools_keeps_the_winner_and_the_key() -> anyhow::Result<()> {
    let text = |members: &str| {
        [
            say("y"),
            say("x"),
            format!("target(name = \"G\", driver = \"group\", deps = [{members}])\n"),
            "target(name = \"t\", driver = \"bash\", out = \"t.txt\", run = \"printf t > $OUT\", \
             transitive = {\"tools\": [\":G\"]})\n"
                .to_owned(),
            using("deps = [\":t\"]", "say > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("\":y\", \":x\""), &text("\":x\", \":y\""), "x").await
}

/// `text` of a dep `//x:g` gives `x`. Of `//x/y:g` it gives `y` under another
/// key. Of `//x:renamed` it is the same build as of `//x:g`. The three re-export
/// the same `files` of `x/f` and `x/y/f`, so a consumer can tell them apart only
/// by the package of the target it named.
async fn assert_package_is_keyed(files: &str, text: impl Fn(&str) -> String) -> anyhow::Result<()> {
    let kept = |name: &str| {
        format!(
            "target(name = \"{name}\", driver = \"relocate\", dep = \"//:both\", \
             include = [\"{files}\"])\n"
        )
    };
    let beside = [
        (
            "",
            "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
             run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f; chmod +x x/f x/y/f\")\n",
        ),
        ("x", &[kept("g"), kept("renamed")].concat()),
        ("x/y", &kept("g")),
    ];

    let [x, y] = both_beside(&beside, &text("//x:g"), &text("//x/y:g")).await?;
    assert_eq!([x.0.as_str(), y.0.as_str()], ["x", "y"]);
    assert_ne!(x.1, y.1, "another package must move the key");

    let [x, renamed] = both_beside(&beside, &text("//x:g"), &text("//x:renamed")).await?;
    assert_eq!([x.0.as_str(), renamed.0.as_str()], ["x", "x"]);
    assert_eq!(x.1, renamed.1, "a rename in one package must not");
    Ok(())
}

/// `$TOOL_ROOT` is the tool's package directory. A tool is one file, and it
/// is under both packages.
#[tokio::test]
async fn a_tools_package_is_in_the_key_but_not_its_name() -> anyhow::Result<()> {
    assert_package_is_keyed("x/y/f", |tool| {
        using(
            &format!("tools = [\"{tool}\"]"),
            "printf %s ${TOOL_ROOT##*/} > $OUT",
        )
    })
    .await
}

/// `//:both`, which makes `x/f` holding `x` and `x/y/f` holding `y`.
const BOTH: &str = "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
                    run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f\")\n";

/// Two `relocate`s of one content, each giving another file of it, or the same
/// two files the other way round. A consumer swapped from one to the other is
/// another build.
#[tokio::test]
async fn swapping_two_relocates_of_one_content_moves_the_key() {
    for (one, two, want) in [
        // The two differ in their options...
        (
            r#"dep = "//:both", include = ["x/f"], rename = "f""#,
            r#"dep = "//:both", include = ["x/y/f"], rename = "f""#,
            ["x", "y"],
        ),
        // ...or in the reference to the dep alone.
        (
            r#"dep = "//:both[x/f]", rename = "f""#,
            r#"dep = "//:both[x/y/f]", rename = "f""#,
            ["x", "y"],
        ),
        (
            r#"dep = "//:both", rename = {"x/f": "a", "x/y/f": "b"}"#,
            r#"dep = "//:both", rename = {"x/f": "b", "x/y/f": "a"}"#,
            ["xy", "yx"],
        ),
    ] {
        let text = |dep: &str| {
            [
                format!("target(name = \"one\", driver = \"relocate\", {one})\n"),
                format!("target(name = \"two\", driver = \"relocate\", {two})\n"),
                using(&format!("deps = [\"{dep}\"]"), "cat $SRC > $OUT"),
            ]
            .concat()
        };
        let [first, second] = both_beside(&[("", BOTH)], &text(":one"), &text(":two"))
            .await
            .expect("build :use twice");
        assert_eq!([first.0.as_str(), second.0.as_str()], want, "{one}");
        assert_ne!(first.1, second.1, "{one}: the key must move");
    }
}

/// Two `cfg` files of different content on one path are refused in either order.
/// Otherwise the order of a list, which no key holds, would decide which file a
/// consumer reads. The `relocate` whose dep is a group of the two refuses them,
/// and so does the sandbox of a consumer of two `relocate`s.
#[tokio::test]
async fn files_relocated_onto_one_path_are_refused_in_any_order() {
    let cfg = |text: &str| {
        format!(
            "target(name = \"cfg\", driver = \"bash\", out = \"out/cfg\", \
             run = \"printf {text} > $OUT\")\n\
             target(name = \"etc\", driver = \"relocate\", dep = \":cfg\", rename = \"etc/cfg\")\n"
        )
    };
    let members = |deps: &str| {
        format!(
            "target(name = \"g\", driver = \"group\", deps = [{deps}])\n\
             target(name = \"r\", driver = \"relocate\", dep = \":g\", \
             rename = {{\"a/out/cfg\": \"etc/cfg\", \"b/out/cfg\": \"etc/cfg\"}})\n{}",
            using("deps = [\":r\"]", "cat $SRC > $OUT"),
        )
    };
    let relocates = |deps: &str| using(&format!("deps = [{deps}]"), "cat $SRC > $OUT");
    for (texts, parts) in [
        (
            [
                members("\"//a:cfg\", \"//b:cfg\""),
                members("\"//b:cfg\", \"//a:cfg\""),
            ],
            [
                "//p:r",
                "//a:cfg",
                "//b:cfg",
                "a/out/cfg",
                "b/out/cfg",
                "etc/cfg",
            ]
            .as_slice(),
        ),
        (
            [
                relocates("\"//a:etc\", \"//b:etc\""),
                relocates("\"//b:etc\", \"//a:etc\""),
            ],
            ["//a:etc", "//b:etc", "etc/cfg"].as_slice(),
        ),
    ] {
        for text in texts {
            let ws = workspace("p", &text);
            rewrite_build(&ws, "a", &cfg("a"));
            rewrite_build(&ws, "b", &cfg("b"));
            let err = match build(&ws, "//p:use").await {
                Ok(built) => panic!("must be refused, built {:?} of: {text}", built.out),
                Err(err) => format!("{err:#}"),
            };
            for part in parts {
                assert!(err.contains(part), "{part} is not in: {err}");
            }
        }
    }
}

/// One request reads two `relocate`s of one content, each giving another file
/// of it, and gets the value of each. A read is memoized under its producer's
/// key, and that key holds the `relocate`'s address and options.
#[tokio::test]
async fn relocates_of_one_content_are_read_apart() {
    for [one, two] in [
        [
            r#"dep = "//:both", include = ["x/f"], prefix = "l""#,
            r#"dep = "//:both", include = ["x/y/f"], prefix = "l""#,
        ],
        [
            r#"dep = "//:both[x/f]", prefix = "l""#,
            r#"dep = "//:both[x/y/f]", prefix = "l""#,
        ],
    ] {
        let text = [
            format!("target(name = \"one\", driver = \"relocate\", {one})\n"),
            format!("target(name = \"two\", driver = \"relocate\", {two})\n"),
            "target(name = \"use\", driver = \"bash\", out = \"o\", \
             run = \"printf %s ${read://p:one}${read://p:two} > $OUT\")\n"
                .to_owned(),
        ]
        .concat();
        let [read, _] = both_beside(&[("", BOTH)], &text, &text)
            .await
            .expect("build :use");
        assert_eq!(read.0, "xy", "{one}");
    }
}

/// `:show` prints the files of `:r`, a `relocate` of the group `:n`, whose
/// member is `//x:t` and then `//x/y:t`, both the target `t`. What it prints
/// each time, and whether the keys of `:r` and of `:show` are the same.
async fn moved_to_another_package(
    t: &str,
    options: &str,
) -> anyhow::Result<([String; 2], [bool; 2])> {
    let text = |member: &str| {
        format!(
            "target(name = \"n\", driver = \"group\", deps = [\"{member}\"])\n\
             target(name = \"r\", driver = \"relocate\", dep = \":n\", {options})\n\
             target(name = \"show\", driver = \"bash\", out = \"o.out\", deps = [\":r\"], \
             run = \"for f in $SRC; do cat $f; printf ' %s ' ${{f##*/ws/}}; done > $OUT\")\n"
        )
    };
    let ws = workspace("p", &text("//x:t"));
    rewrite_build(&ws, "", BOTH);
    rewrite_build(&ws, "x", t);
    rewrite_build(&ws, "x/y", t);
    let addrs = ["//p:r", "//p:show"];
    let first = build_all(&ws, &addrs).await?;
    rewrite_build(&ws, "p", &text("//x/y:t"));
    let second = build_all(&ws, &addrs).await?;
    let ([r, show], [r2, show2]) = (first.as_slice(), second.as_slice()) else {
        anyhow::bail!("two targets, built twice");
    };
    Ok((
        [show.out.clone(), show2.out.clone()],
        [r.hashin == r2.hashin, show.hashin == show2.hashin],
    ))
}

/// The `relocate` drops the output `x`, and re-exports it once `x` is a support
/// file: its view adds no moved path either way, and only the second one
/// stages `x` beside the tool.
#[tokio::test]
async fn a_dropped_output_turned_support_file_moves_the_key() -> anyhow::Result<()> {
    let text = |outputs: &str| {
        format!(
            r#"
target(name = "t", driver = "bash", {outputs}, run = """printf x > x
cat > y <<'EOF'
#!/bin/sh
if [ -e "$(dirname "$(readlink -f "$0")")/x" ]; then printf with; else printf without; fi
EOF
chmod +x y""")
target(name = "g", driver = "relocate", dep = ":t", include = ["p/y"])
{}"#,
            using("tools = [\":g\"]", "y > $OUT"),
        )
    };
    assert_moves(
        &text(r#"out = {"a": "x", "b": "y"}"#),
        &text(r#"out = {"b": "y"}, support_files = ["x"]"#),
        ["without", "with"],
    )
    .await
}

/// A dep that emits the same paths from another package is relocated to the
/// same files, whatever the option: a pattern or a prefix is never relative to
/// the dep's package. So neither the `relocate`'s key nor its consumer's holds
/// the package, and both stay.
#[tokio::test]
async fn moving_a_relocated_dep_keeps_the_keys_with_the_paths() {
    let t =
        "target(name = \"t\", driver = \"relocate\", dep = \"//:both\", include = [\"**/f\"])\n";
    for (options, want) in [
        ("prefix = \"lib\"", "x lib/x/f y lib/x/y/f "),
        ("strip_prefix = \"x\"", "x f y y/f "),
        ("include = [\"x/f\"]", "x x/f "),
        ("exclude = [\"x/f\"]", "y x/y/f "),
        ("rename = {\"x/f\": \"g\"}", "x g y x/y/f "),
    ] {
        let (outs, same_keys) = moved_to_another_package(t, options)
            .await
            .expect("build :show twice");
        assert_eq!(outs, [want, want], "{options}");
        assert_eq!(same_keys, [true, true], "{options}: the keys must stay");
    }
}

/// The two files put the same bytes one after the other: text then path.
#[tokio::test]
async fn a_text_file_that_moves_a_piece_of_its_path_into_its_text_moves_the_key()
-> anyhow::Result<()> {
    let text = |text: &str, out: &str| {
        format!("target(name = \"t\", driver = \"textfile\", text = \"{text}\", out = \"{out}\")\n")
            + &using("deps = [\":t\"]", "cat $SRC > $OUT")
    };
    assert_moves(&text("A", "q/p/z"), &text("Ap/q/", "z"), ["A", "Ap/q/"]).await
}

/// A dep that emits other paths from another package: the `relocate` gives
/// them, and its key and its consumer's move.
#[tokio::test]
async fn moving_a_relocated_dep_moves_the_keys_with_the_paths() {
    let t = "target(name = \"t\", driver = \"bash\", out = \"f\", run = \"printf t > $OUT\")\n";
    let (outs, same_keys) = moved_to_another_package(t, "prefix = \"lib\"")
        .await
        .expect("build :show twice");
    assert_eq!(outs, ["t lib/x/f ", "t lib/x/y/f "]);
    assert_eq!(same_keys, [false, false], "the keys must move");
}

/// A target `name` writing `text` to `file`.
fn leaf_at(name: &str, file: &str, text: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"{file}\", \
         run = \"printf {text} > $OUT\")\n"
    )
}

/// A `use` of a driver that is no shell, and a `show` that prints what it made.
fn shown(driver: &str, args: &str, show: &str) -> String {
    format!(
        "target(name = \"use\", driver = \"{driver}\", {args})\n\
         target(name = \"show\", driver = \"bash\", out = \"show.out\", deps = [\":use\"], \
         run = \"{show} > $OUT\")\n"
    )
}

/// What `:show` prints of `before` and of `after`, and whether the keys are the
/// same in both: that of `:use` and that of its consumer `:show`, which stay or
/// move together.
async fn show_both(before: &str, after: &str) -> anyhow::Result<([String; 2], bool)> {
    let ws = workspace("p", before);
    let addrs = ["//p:use", "//p:show"];
    let first = build_all(&ws, &addrs).await?;
    rewrite_build(&ws, "p", after);
    let second = build_all(&ws, &addrs).await?;
    let ([used, show], [used2, show2]) = (first.as_slice(), second.as_slice()) else {
        anyhow::bail!("two targets, built twice");
    };
    let same = used.hashin == used2.hashin;
    anyhow::ensure!(
        same == (show.hashin == show2.hashin),
        "only one of the two keys moved; :use kept its own: {same}"
    );
    Ok(([show.out.clone(), show2.out.clone()], same))
}

/// An `archive.create` of the two deps, and the content of each member in
/// name order.
fn packed(deps: &str) -> String {
    shown(
        "archive.create",
        &format!("deps = [{deps}], format = \"tar\", out = \"u.tar\""),
        "tar -xOf $SRC",
    )
}

#[tokio::test]
async fn renaming_a_packed_dep_keeps_the_key() -> anyhow::Result<()> {
    // The names sort the other way round after the rename.
    let text = |one: &str, two: &str| {
        [
            leaf_at(one, "one.txt", "1"),
            leaf_at(two, "two.txt", "2"),
            packed(&format!("\":{one}\", \":{two}\"")),
        ]
        .concat()
    };
    let (outs, same_key) = show_both(&text("a", "b"), &text("z", "y")).await?;
    assert_eq!(outs, ["12", "12"]);
    assert!(same_key, "the key must stay");
    Ok(())
}

#[tokio::test]
async fn packed_deps_trading_contents_move_the_key() -> anyhow::Result<()> {
    let text = |one: &str, two: &str| {
        [
            leaf_at("a", "one.txt", one),
            leaf_at("b", "two.txt", two),
            packed("\":a\", \":b\""),
        ]
        .concat()
    };
    let (outs, same_key) = show_both(&text("1", "2"), &text("2", "1")).await?;
    assert_eq!(outs, ["12", "21"]);
    assert!(!same_key, "the key must move");
    Ok(())
}

/// Two archives, `one` of a file holding `1` and `two` of one holding `2`, and
/// an `archive.extract` of `src`.
fn extracted(one: &str, two: &str, src: &str) -> String {
    let archive = |name: &str, text: &str| {
        format!(
            "{}target(name = \"{name}\", driver = \"archive.create\", deps = [\":f{text}\"], \
             format = \"tar\", out = \"{text}/a.tar\", strip_prefix = \"p/d{text}\")\n",
            leaf_at(&format!("f{text}"), &format!("d{text}/f.txt"), text)
        )
    };
    [
        archive(one, "1"),
        archive(two, "2"),
        shown("archive.extract", &format!("src = \":{src}\""), "cat $SRC"),
    ]
    .concat()
}

#[tokio::test]
async fn renaming_an_extracted_archive_keeps_the_key() -> anyhow::Result<()> {
    let (outs, same_key) = show_both(
        &extracted("one", "two", "one"),
        &extracted("renamed", "two", "renamed"),
    )
    .await?;
    assert_eq!(outs, ["1", "1"]);
    assert!(same_key, "the key must stay");
    Ok(())
}

#[tokio::test]
async fn extracting_another_archive_moves_the_key() -> anyhow::Result<()> {
    let (outs, same_key) = show_both(
        &extracted("one", "two", "one"),
        &extracted("one", "two", "two"),
    )
    .await?;
    assert_eq!(outs, ["1", "2"]);
    assert!(!same_key, "the key must move");
    Ok(())
}

/// Two templates, `one` and `two`, and a rendering of `src`.
fn rendered(one: &str, two: &str, src: &str) -> String {
    [
        leaf_at(one, "one.tmpl", "'1{{ v }}'"),
        leaf_at(two, "two.tmpl", "'2{{ v }}'"),
        shown(
            "template",
            &format!("src = \":{src}\", out = \"u.txt\", vars = {{\"v\": \"x\"}}"),
            "cat $SRC",
        ),
    ]
    .concat()
}

#[tokio::test]
async fn renaming_a_template_keeps_the_key() -> anyhow::Result<()> {
    let (outs, same_key) = show_both(
        &rendered("one", "two", "one"),
        &rendered("renamed", "two", "renamed"),
    )
    .await?;
    assert_eq!(outs, ["1x", "1x"]);
    assert!(same_key, "the key must stay");
    Ok(())
}

#[tokio::test]
async fn rendering_another_template_moves_the_key() -> anyhow::Result<()> {
    let (outs, same_key) = show_both(
        &rendered("one", "two", "one"),
        &rendered("one", "two", "two"),
    )
    .await?;
    assert_eq!(outs, ["1x", "2x"]);
    assert!(!same_key, "the key must move");
    Ok(())
}

/// A `relocate` of a group `g` of the deps, and the content of each file in
/// path order.
fn relocated(g: &str, deps: &str) -> String {
    [
        format!("target(name = \"{g}\", driver = \"group\", deps = [{deps}])\n"),
        shown(
            "relocate",
            &format!("dep = \":{g}\", prefix = \"lib\""),
            "cat $SRC",
        ),
    ]
    .concat()
}

/// The dep, a group, is renamed along with its members, whose names then sort
/// the other way round.
#[tokio::test]
async fn renaming_a_relocated_dep_keeps_the_key() -> anyhow::Result<()> {
    let text = |g: &str, one: &str, two: &str| {
        [
            leaf_at(one, "one.txt", "1"),
            leaf_at(two, "two.txt", "2"),
            relocated(g, &format!("\":{one}\", \":{two}\"")),
        ]
        .concat()
    };
    let (outs, same_key) = show_both(&text("g", "a", "b"), &text("h", "z", "y")).await?;
    assert_eq!(outs, ["12", "12"]);
    assert!(same_key, "the key must stay");
    Ok(())
}

#[tokio::test]
async fn relocated_deps_trading_contents_move_the_key() -> anyhow::Result<()> {
    let text = |one: &str, two: &str| {
        [
            leaf_at("a", "one.txt", one),
            leaf_at("b", "two.txt", two),
            relocated("g", "\":a\", \":b\""),
        ]
        .concat()
    };
    let (outs, same_key) = show_both(&text("1", "2"), &text("2", "1")).await?;
    assert_eq!(outs, ["12", "21"]);
    assert!(!same_key, "the key must move");
    Ok(())
}
