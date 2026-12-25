//! A key binds which content a target reads where (its inputs' `origin_id`s),
//! and never the address of what produced it (`docs/CACHE_KEYS.md`).
//!
//! Two halves, for own deps, group members, tools and merged `transitive`
//! inputs alike: inputs that trade places move the key and the output, and a
//! rename or a reorder that hands the run the same files in the same places
//! moves neither, because `$SRC` lists the files of a name by path.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::group_scoped_keys::{Built, build, build_all, rewrite_build, workspace};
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
/// and `$LIST_SRC` list each file once. The target's own inputs are told apart
/// from the merged ones: two that trade contents move the key, although the
/// run is shown the same files.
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

/// `text` of a dep `//x:g` gives `x`; of `//x/y:g` it gives `y` under another
/// key, and of `//x:renamed` it is the same build. The three re-export the
/// same `files` of `x/f` and `x/y/f`, so a consumer can tell them apart only
/// by the package of the target it named.
async fn assert_package_is_keyed(files: &str, text: impl Fn(&str) -> String) -> anyhow::Result<()> {
    let group = |name: &str| {
        format!(
            "target(name = \"{name}\", driver = \"group\", deps = [\"//:both\"], \
             include = [\"{files}\"])\n"
        )
    };
    let beside = [
        (
            "",
            "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
             run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f; chmod +x x/f x/y/f\")\n",
        ),
        ("x", &[group("g"), group("renamed")].concat()),
        ("x/y", &group("g")),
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

/// `//x:g` and `//x/y:g` re-export the same two files, and `:one` and `:two`
/// each keep the one their pattern names in its dep's package. The two views
/// have one source and one transform, and only the package tells them apart.
#[tokio::test]
async fn switching_to_a_relocating_group_of_another_package_moves_the_key() {
    let group = "target(name = \"g\", driver = \"group\", deps = [\"//:both\"], \
                 include = [\"**/f\"])\n";
    let beside = [
        (
            "",
            "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
             run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f\")\n",
        ),
        ("x", group),
        ("x/y", group),
    ];
    let text = |dep: &str| {
        [
            "target(name = \"one\", driver = \"group\", deps = [\"//x:g\"], include = [\"f\"])\n",
            "target(name = \"two\", driver = \"group\", deps = [\"//x/y:g\"], include = [\"f\"])\n",
            &using(&format!("deps = [\"{dep}\"]"), "cat $SRC > $OUT"),
        ]
        .concat()
    };
    let [one, two] = both_beside(&beside, &text(":one"), &text(":two"))
        .await
        .expect("build :use twice");
    assert_eq!([one.0.as_str(), two.0.as_str()], ["x", "y"]);
    assert_ne!(one.1, two.1, "the key must move");
}

/// `:g` puts the two `cfg` files of different content on one path. Which of
/// them a consumer read depended on the order of the list, which no key
/// holds, so a swap was served the other order's build.
#[tokio::test]
async fn deps_a_group_relocates_onto_one_path_are_refused_in_any_order() {
    let cfg = |text: &str| {
        format!(
            "target(name = \"cfg\", driver = \"bash\", out = \"out/cfg\", \
             run = \"printf {text} > $OUT\")\n"
        )
    };
    let text = |deps: &str| {
        format!(
            "target(name = \"g\", driver = \"group\", deps = [{deps}], strip_prefix = \"out\")\n{}",
            using("deps = [\":g\"]", "cat $SRC > $OUT"),
        )
    };
    let ws = workspace("p", &text("\"//a:cfg\", \"//b:cfg\""));
    rewrite_build(&ws, "a", &cfg("a"));
    rewrite_build(&ws, "b", &cfg("b"));
    let first = build(&ws, "//p:use").await.map(|b| b.out);
    rewrite_build(&ws, "p", &text("\"//b:cfg\", \"//a:cfg\""));
    let swapped = build(&ws, "//p:use").await.map(|b| b.out);
    let (Err(first), Err(swapped)) = (&first, &swapped) else {
        panic!("both orders must be refused, got {first:?} then {swapped:?}");
    };
    for err in [first, swapped] {
        let err = format!("{err:#}");
        for part in ["//p:g", "//a:cfg", "//b:cfg", "a/out/cfg", "b/out/cfg"] {
            assert!(err.contains(part), "{part} is not in: {err}");
        }
    }
}

/// Two relocating groups of the same content that keep another file of it,
/// each matching `f` relative to its dep's package. One request reads both,
/// and each gives its own value: a read is memoized under its producer's key,
/// and a relocating group's holds its deps' addresses.
#[tokio::test]
async fn relocating_groups_of_one_content_are_read_apart() {
    let group = "target(name = \"g\", driver = \"group\", deps = [\"//:both\"], \
                 include = [\"**/f\"])\n";
    let beside = [
        (
            "",
            "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
             run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f\")\n",
        ),
        ("x", group),
        ("x/y", group),
    ];
    let text = [
        "target(name = \"one\", driver = \"group\", deps = [\"//x:g\"], include = [\"f\"])\n",
        "target(name = \"two\", driver = \"group\", deps = [\"//x/y:g\"], include = [\"f\"])\n",
        "target(name = \"use\", driver = \"bash\", out = \"o\", \
         run = \"printf %s ${read://p:one}${read://p:two} > $OUT\")\n",
    ]
    .concat();
    let [read, _] = both_beside(&beside, &text, &text)
        .await
        .expect("build :use");
    assert_eq!(read.0, "xy");
}

/// `:one` relocates the aggregate `:n`, whose member moves to another
/// package: the same content, so only the member's address says which file
/// `f` is now. The key of `:one`, which a `${read://…}` of it is memoized
/// under, holds that address.
#[tokio::test]
async fn a_relocating_groups_key_holds_the_package_of_a_nested_member() {
    let group = "target(name = \"g\", driver = \"group\", deps = [\"//:both\"], \
                 include = [\"**/f\"])\n";
    let text = |member: &str| {
        format!(
            "target(name = \"n\", driver = \"group\", deps = [\"{member}\"])\n\
             target(name = \"one\", driver = \"group\", deps = [\":n\"], include = [\"f\"])\n"
        )
    };
    let ws = workspace("p", &text("//x:g"));
    rewrite_build(
        &ws,
        "",
        "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
         run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f\")\n",
    );
    rewrite_build(&ws, "x", group);
    rewrite_build(&ws, "x/y", group);
    let first = build(&ws, "//p:one").await.expect("build :one of //x:g");
    rewrite_build(&ws, "p", &text("//x/y:g"));
    let second = build(&ws, "//p:one").await.expect("build :one of //x/y:g");
    assert_eq!([first.out.as_str(), second.out.as_str()], ["x", "y"]);
    assert_ne!(first.hashin, second.hashin, "the key must move");
}

/// What `:show` prints of a relocating group of `//x:g`, then of `//x/y:g`,
/// and the key of `:show` in both. The two re-export the same `x/f` and
/// `x/y/f`, so only the package of the group's dep differs.
async fn moved_to_another_package(transform: &str) -> anyhow::Result<[(String, String); 2]> {
    let reexport = "target(name = \"g\", driver = \"group\", deps = [\"//:both\"], \
                    include = [\"**/f\"])\n";
    let text = |dep: &str| {
        format!(
            "target(name = \"t\", driver = \"group\", deps = [\"{dep}\"], {transform})\n\
             target(name = \"show\", driver = \"bash\", out = \"o.out\", deps = [\":t\"], \
             run = \"cat $SRC > $OUT\")\n"
        )
    };
    let ws = workspace("p", &text("//x:g"));
    rewrite_build(
        &ws,
        "",
        "target(name = \"both\", driver = \"bash\", out = [\"x/f\", \"x/y/f\"], \
         run = \"mkdir -p x/y; printf x > x/f; printf y > x/y/f\")\n",
    );
    rewrite_build(&ws, "x", reexport);
    rewrite_build(&ws, "x/y", reexport);
    let first = build(&ws, "//p:show").await?;
    rewrite_build(&ws, "p", &text("//x/y:g"));
    let second = build(&ws, "//p:show").await?;
    Ok([(first.out, first.hashin), (second.out, second.hashin)])
}

/// The group's patterns match relative to its dep's package, so moving the dep
/// can select another file of the same content.
#[tokio::test]
async fn moving_a_relocated_dep_moves_the_consumers_key_with_the_paths() {
    let [x, y] = moved_to_another_package("include = [\"f\"]")
        .await
        .expect("build :show twice");
    assert_eq!([x.0.as_str(), y.0.as_str()], ["x", "y"]);
    assert_ne!(x.1, y.1, "the key must move");
}

/// The group drops the output `x`, and re-exports it once `x` is a support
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
target(name = "g", driver = "group", deps = [":t"], include = ["y"])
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

/// Where the paths come out the same the consumer cannot see the move, even
/// under a transform that could have shown it.
#[tokio::test]
async fn moving_a_relocated_dep_keeps_the_consumers_key_with_the_paths() {
    for transform in ["prefix = \"lib\"", "include = [\"**/f\"]"] {
        let [x, y] = moved_to_another_package(transform)
            .await
            .expect("build :show twice");
        assert_eq!([x.0.as_str(), y.0.as_str()], ["xy", "xy"], "{transform}");
        assert_eq!(x.1, y.1, "{transform}: the key must stay");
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

/// What `:show` prints of `before` and of `after`, and whether the key of
/// `:use` is the same in both.
async fn show_both(before: &str, after: &str) -> anyhow::Result<([String; 2], bool)> {
    let ws = workspace("p", before);
    let addrs = ["//p:use", "//p:show"];
    let mut first = build_all(&ws, &addrs).await?;
    rewrite_build(&ws, "p", after);
    let mut second = build_all(&ws, &addrs).await?;
    let last = |built: &mut Vec<Built>| built.pop().context("no build of :show");
    let outs = [last(&mut first)?.out, last(&mut second)?.out];
    let keys = [last(&mut first)?.hashin, last(&mut second)?.hashin];
    Ok((outs, keys[0] == keys[1]))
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

/// A relocating group of the deps, and the content of each file in path order.
fn relocated(deps: &str) -> String {
    shown(
        "group",
        &format!("deps = [{deps}], prefix = \"lib\""),
        "cat $SRC",
    )
}

/// The group's own key holds its deps' addresses, since its patterns match
/// relative to their packages. Its consumer's holds the paths it gives, which
/// a rename leaves as they are.
#[tokio::test]
async fn renaming_a_relocated_dep_keeps_the_consumers_key() -> anyhow::Result<()> {
    let text = |one: &str, two: &str| {
        [
            leaf_at(one, "one.txt", "1"),
            leaf_at(two, "two.txt", "2"),
            relocated(&format!("\":{one}\", \":{two}\"")),
        ]
        .concat()
    };
    let ws = workspace("p", &text("a", "b"));
    let addrs = ["//p:use", "//p:show"];
    let first = build_all(&ws, &addrs).await?;
    rewrite_build(&ws, "p", &text("z", "y"));
    let second = build_all(&ws, &addrs).await?;
    let ([group, show], [group2, show2]) = (first.as_slice(), second.as_slice()) else {
        anyhow::bail!("two targets, built twice");
    };
    assert_eq!([show.out.as_str(), show2.out.as_str()], ["12", "12"]);
    assert_ne!(group.hashin, group2.hashin, "the group's key must move");
    assert_eq!(show.hashin, show2.hashin, "the consumer's key must stay");
    Ok(())
}

#[tokio::test]
async fn relocated_deps_trading_contents_move_the_key() -> anyhow::Result<()> {
    let text = |one: &str, two: &str| {
        [
            leaf_at("a", "one.txt", one),
            leaf_at("b", "two.txt", two),
            relocated("\":a\", \":b\""),
        ]
        .concat()
    };
    let (outs, same_key) = show_both(&text("1", "2"), &text("2", "1")).await?;
    assert_eq!(outs, ["12", "21"]);
    assert!(!same_key, "the key must move");
    Ok(())
}
