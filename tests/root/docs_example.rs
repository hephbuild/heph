//! The code that `docs/PLUGINS.md` shows is built and tested, and not a copy
//! that has gone stale: the plugin `crates/plugin-example`, and a plugin with a
//! host, `tests/fixture/text_host.rs`.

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

/// The `rust` block of the docs after `intro` is what `code`, the file `path`,
/// marks as shown.
fn shows(intro: &str, path: &str, code: &str) {
    let code = between(
        code,
        "// Shown in docs/PLUGINS.md from here:\n",
        "// To here.\n",
    );
    let docs = between(DOCS, &format!("{intro}\n\n```rust\n"), "```\n");
    if let Some((shown, is)) = docs
        .lines()
        .chain(["(the end)"])
        .zip(code.lines().chain(["(the end)"]))
        .find(|(shown, is)| shown != is)
    {
        panic!(
            "docs/PLUGINS.md shows a line that {path} has otherwise. Change the \
             `rust` block of docs/PLUGINS.md to the code:\n\
             shown: {shown}\ncode:  {is}"
        );
    }
}

#[test]
fn the_docs_show_the_smallest_plugin_as_it_is() {
    let code = include_str!("../../crates/plugin-example/src/lib.rs");
    let path = "crates/plugin-example/src/lib.rs";
    shows("its provider, `Hello`:", path, code);
}

#[test]
fn the_docs_show_a_plugin_with_a_host_as_it_is() {
    let code = include_str!("../fixture/text_host.rs");
    let path = "tests/fixture/text_host.rs";
    shows("the host `text.lines`:", path, code);
}
