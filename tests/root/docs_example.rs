//! The plugin that `docs/PLUGINS.md` shows is `crates/plugin-smallest`, which is
//! built and tested, and not a copy that has gone stale.

const CODE: &str = include_str!("../../crates/plugin-smallest/src/lib.rs");
const DOCS: &str = include_str!("../../docs/PLUGINS.md");

/// What stands between the one `from` and the next `to`.
fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let [_, rest] = text.split(from).collect::<Vec<_>>()[..] else {
        panic!("not exactly one {from:?}");
    };
    let (shown, _) = rest
        .split_once(to)
        .unwrap_or_else(|| panic!("no {to:?} after {from:?}"));
    shown
}

#[test]
fn the_docs_show_the_smallest_plugin_as_it_is() {
    let code = between(
        CODE,
        "// Shown in docs/PLUGINS.md from here:\n",
        "// To here.\n",
    );
    let docs = between(DOCS, "its provider, `Hello`:\n\n```rust\n", "```\n");
    if let Some((shown, is)) = docs
        .lines()
        .chain(["(the end)"])
        .zip(code.lines().chain(["(the end)"]))
        .find(|(shown, is)| shown != is)
    {
        panic!(
            "docs/PLUGINS.md shows a line that crates/plugin-smallest/src/lib.rs has \
             otherwise. Change the `rust` block of docs/PLUGINS.md to the code:\n\
             shown: {shown}\ncode:  {is}"
        );
    }
}
