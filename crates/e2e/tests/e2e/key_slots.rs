//! A key binds which content fills which slot of a target, and never the
//! address of what produced it (`docs/CACHE_KEYS.md`).
//!
//! Two halves, for own deps, group members, tools and merged `transitive`
//! inputs alike: inputs that trade places move the key and the output, and a
//! rename or a reorder that hands the run the same files in the same slots
//! moves neither, because `$SRC` lists a slot's files by path.

use crate::group_scoped_keys::{build, rewrite_build, workspace};
use anyhow::Context as _;

/// Build `//p:use` of `before`, then of `after`, in one workspace: the output
/// and the key of each.
async fn both(before: &str, after: &str) -> anyhow::Result<[(String, String); 2]> {
    let ws = workspace("p", before);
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
/// merged input's id is derived from the declarer's address.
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

/// `$SRC` lists the files of a slot by path: across a dep's two outputs, a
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

/// Two tools of one group with one file name: the one with the smaller path
/// is on `PATH`, whatever the order they are listed in.
#[tokio::test]
async fn tools_sharing_a_name_resolve_the_same_in_any_order() -> anyhow::Result<()> {
    let text = |tools: &str| {
        let tool = |name: &str| {
            format!(
                "target(name = \"{name}\", driver = \"bash\", out = \"{name}/say\", \
                 run = \"printf '#!/bin/sh\\\\nprintf {name}' > $OUT; chmod +x $OUT\")\n"
            )
        };
        [
            tool("y"),
            tool("x"),
            using(&format!("tools = [{tools}]"), "say > $OUT"),
        ]
        .concat()
    };
    assert_stays(&text("\":y\", \":x\""), &text("\":x\", \":y\""), "x").await
}
