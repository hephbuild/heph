//! Nothing but `plugin-abi` knows that the plugin protocol has numbers.
//!
//! heph and a plugin agree on a number when they connect, and `plugin-abi` turns whatever the other
//! side speaks into the newest messages, and back. The engine, the host's adapters and the SDK see
//! those messages, and ask whether a feature is there. If their code asked for a number, or for what
//! an old number had, it would have to be right for every later number too. No test of the newest
//! number could notice that it is not.
//!
//! The compiler refuses what it can: `protocol::wire` and `protocol::reshapes`, which hold the
//! retired elements, are private. Some items have to be public, because generated code outside the
//! crate names them too. This gate refuses those by name.
//!
//! It scans the non-test code of every crate that depends on `plugin-abi`. The host and the SDK are
//! read whole, because they pass its types on. Elsewhere it reads only a file that names
//! `plugin-abi`, because `number` and `since` are ordinary words. Comments and string literals are
//! not checked.

use super::execrunner_gate::repo_root;
use super::plugin_agnostic_gate::{Scanned, non_test_sources, scan};
use std::path::Path;

/// The crates whose files are all read, also those that do not name `plugin-abi`.
const WHOLE: [&str; 3] = [
    "crates/host-api",
    "crates/plugin-runtime",
    "crates/plugin-sdk",
];

/// The names by which `plugin-abi` shows a number, or what an older one had.
const WORDS: [&str; 15] = [
    "convert", "number", "since", "until", "digests", "ledger", "Ledger", "NEWEST", "Newest",
    "Past", "Wire", "reshape", "reshapes", "revs", "vectors",
];

/// The exceptions: below which path, which word, and why.
const ALLOWED: [(&str, &str, &str); 3] = [
    (
        "crates/host-api/src",
        "convert",
        "a plugin's tree is made from an `Asset`, on both sides",
    ),
    (
        "crates/plugin-runtime/src",
        "convert",
        "the one way between the messages and heph's own types. It follows the newest number",
    ),
    (
        "crates/plugin-sdk/src",
        "convert",
        "the same, on the plugin's side",
    ),
];

/// What a crate may re-export of `plugin-abi`, so that a crate that depends on it can name that too:
/// in which file, which line, and why.
const HANDED_ON: [(&str, &str, &str); 2] = [
    (
        "crates/plugin-sdk/src/serve/mod.rs",
        "pub use plugin_abi::capi;",
        "`export!` writes the C entry with it, and the C layer has no number",
    ),
    (
        "crates/plugin-sdk/src/lib.rs",
        "pub use plugin_abi::link::{",
        "a relay calls and serves objects of the link, which knows bytes and no number",
    ),
];

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `name` followed by nothing but digits, `digits` of them or any number from one.
fn numbered(word: &str, name: &str, digits: Option<usize>) -> bool {
    word.strip_prefix(name).is_some_and(|rest| {
        !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && digits.is_none_or(|n| rest.len() == n)
    })
}

/// What a line of code names that belongs to `plugin-abi` alone.
fn named(code: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = code;
    let mut last = "";
    while let Some(start) = rest.find(is_ident) {
        let before = rest.get(..start).and_then(|s| s.chars().next_back());
        let tail = rest.get(start..).unwrap_or_default();
        let end = tail.find(|c| !is_ident(c)).unwrap_or(tail.len());
        let (word, after) = tail.split_at(end);
        // The two ends of a hello's range, and not `Iterator::max`.
        let end_of_range =
            matches!(word, "min" | "max") && before == Some('.') && !after.starts_with(['(', ':']);
        // `std` has a `convert` too.
        if (WORDS.contains(&word) && (last, word) != ("std", "convert"))
            || end_of_range
            || numbered(word, "convert", None)
            || numbered(word, "r", Some(4))
        {
            found.push(word);
        }
        last = word;
        rest = after;
    }
    found
}

fn names_plugin_abi(file: &Scanned) -> bool {
    file.code
        .iter()
        .any(|(_, code)| code.contains("plugin_abi"))
}

/// The offending lines of a file, and which of [`ALLOWED`] and [`HANDED_ON`] it made use of.
fn offenders(rel: &Path, file: &Scanned, used: &mut Vec<&'static str>) -> Vec<String> {
    let mut out = Vec::new();
    let at = |n: usize| format!("{}:{n}", rel.display());
    for (n, code) in &file.code {
        for word in named(code) {
            let allowed = ALLOWED
                .iter()
                .find(|(below, what, _)| rel.starts_with(below) && *what == word);
            match allowed {
                Some((below, _, _)) => used.push(below),
                None => out.push(format!("{}: names `{word}`", at(*n))),
            }
        }
        let code = code.trim();
        if code.starts_with("pub use") && code.contains("plugin_abi") {
            let handed_on = HANDED_ON
                .iter()
                .find(|(of, what, _)| rel == Path::new(of) && *what == code);
            match handed_on {
                Some((_, what, _)) => used.push(what),
                None => out.push(format!("{}: hands on `{code}`", at(*n))),
            }
        }
    }
    out
}

/// The crates whose manifest depends on `plugin-abi`, found by the path in that line.
fn dependents() -> Vec<String> {
    let crates = std::fs::read_dir(repo_root().join("crates")).expect("crates/");
    let mut out: Vec<String> = crates
        .map(|entry| entry.expect("an entry of crates/"))
        .filter(|entry| {
            let manifest = std::fs::read_to_string(entry.path().join("Cargo.toml"));
            manifest.is_ok_and(|text| text.contains("path = \"../plugin-abi\""))
        })
        .map(|entry| format!("crates/{}", entry.file_name().to_string_lossy()))
        .collect();
    out.sort();
    out
}

#[test]
fn only_plugin_abi_knows_the_protocols_numbers() {
    let crates = dependents();
    for expected in WHOLE.into_iter().chain(["crates/engine"]) {
        assert!(
            crates.iter().any(|c| c == expected),
            "{expected} no longer depends on plugin-abi by its path, so this gate reads none of it: {crates:?}"
        );
    }
    let crates: Vec<&str> = crates.iter().map(String::as_str).collect();
    let files = non_test_sources(&crates);
    let mut used = Vec::new();
    let mut found = Vec::new();
    for (rel, file) in &files {
        if WHOLE.iter().any(|krate| rel.starts_with(krate)) || names_plugin_abi(file) {
            found.extend(offenders(rel, file, &mut used));
        }
    }
    assert!(
        found.is_empty(),
        "these know of a number of the plugin protocol, which only `plugin-abi` may:\n  {}\n\n\
         Ask whether a feature is there (`Features::has`), and let the converters bring an older \
         peer's messages to today's. If the word means something else here, give that another name.",
        found.join("\n  ")
    );
    // An exemption that nothing uses would hide a later offender.
    let entries = ALLOWED.iter().map(|(below, _, _)| below);
    for entry in entries.chain(HANDED_ON.iter().map(|(_, what, _)| what)) {
        assert!(used.contains(entry), "nothing uses the exemption `{entry}`");
    }
}

/// The modules through which code outside the crate could name a retired element.
#[test]
fn the_retired_elements_are_private() {
    let path = repo_root().join("crates/plugin-abi/src/protocol/mod.rs");
    let code = scan(&std::fs::read_to_string(path).expect("protocol/mod.rs")).code;
    let code: Vec<&str> = code.iter().map(|(_, line)| line.trim()).collect();
    for module in ["wire", "reshapes"] {
        assert!(
            code.contains(&format!("mod {module};").as_str()),
            "`plugin_abi::protocol::{module}` has to be there and private"
        );
    }
    let revs = code.iter().find(|line| line.ends_with("mod revs;"));
    assert!(
        revs.is_none_or(|line| *line == "mod revs;"),
        "`plugin_abi::protocol::revs` has to be private"
    );
}

/// The gate itself, on made-up lines.
#[test]
fn a_made_up_line_is_found() {
    let found = |path: &str, text: &str| offenders(Path::new(path), &scan(text), &mut Vec::new());
    let host = "crates/plugin-runtime/src/made_up.rs";
    for (line, word) in [
        ("if session.agreement().number() >= 2 {}", "number"),
        ("let Terms { number, .. } = cx.terms();", "number"),
        ("if features::PLUGIN_ASSETS.since > 1 {}", "since"),
        ("use plugin_abi::ledger::Entry;", "ledger"),
        ("use plugin_abi::{agree, ledger};", "ledger"),
        ("let newest = features::NEWEST;", "NEWEST"),
        ("type Old = <pb::Def as Message>::Wire;", "Wire"),
        ("use plugin_abi::protocol::revs;", "revs"),
        ("fn f(old: &r0002::Reshapes) {}", "r0002"),
        ("use plugin_abi::convert2::def;", "convert2"),
        ("if theirs.max < 3 {}", "max"),
        ("let low = hello.min;", "min"),
    ] {
        let expected = [format!("{host}:1: names `{word}`")];
        assert_eq!(found(host, line), expected, "{line}");
    }
    // What the host may name, the engine may not.
    let converter = "use plugin_abi::convert::def::target_def_from_pb;";
    assert_eq!(found(host, converter), [""; 0]);
    let engine = "crates/engine/src/made_up.rs";
    assert_eq!(
        found(engine, converter),
        [format!("{engine}:1: names `convert`")]
    );
    assert_eq!(found(engine, "use std::convert::Infallible;"), [""; 0]);
    // A plugin author could name whatever the SDK re-exports.
    let sdk = "crates/plugin-sdk/src/serve/mod.rs";
    assert_eq!(
        found(sdk, "pub use plugin_abi::feature::Feature;"),
        [format!(
            "{sdk}:1: hands on `pub use plugin_abi::feature::Feature;`"
        )]
    );
    assert_eq!(found(sdk, "pub use plugin_abi::capi;"), [""; 0]);

    for fine in [
        "// the number since 2",
        "bail!(\"no whole number since then\");",
        "let numbers = a.iter().max(); let b = a.max(1); let c = xs.max::<u8>();",
        "let r = r01; let converted = convert(renumber);",
        "#[cfg(test)]\nmod tests { fn f() { let number = 1; } }",
        "if features.has(&features::PLUGIN_ASSETS) {}",
    ] {
        assert_eq!(found(host, fine), [""; 0], "{fine}");
    }
}
