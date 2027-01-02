//! Guards which descriptors a child of heph is given.
//!
//! On macOS a child inherits any descriptor that another thread is opening at
//! that moment, such as the output pipe of a running target. The child keeps it
//! open for as long as it lives (`crates/proc/src/descriptors.rs`). Only the
//! child can close it, so every spawn has to ask for that. A spawn that does not
//! ask still works and passes its own tests, but sometimes heph then waits for
//! an unrelated process.
//!
//! So each file must have as many calls to `descriptors::pass_only_stdio` (or
//! `_detached`) as commands built, except for those listed here with a reason.
//! The test only counts: it does not check that a call is on the right command.
//! Test code is left out.

use crate::execrunner_gate::{repo_root, rust_files, workspace_members};
use proc_macro2::token_stream::IntoIter;
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::path::Path;

/// How many commands a file starts without the call, and why that is right.
const UNMARKED: &[(&str, usize, &str)] = &[
    (
        "crates/engine/src/engine/engine.rs",
        1,
        "`fusermount3`: Linux only, where nothing is opened without close-on-exec",
    ),
    (
        "crates/proc/src/proc_exec/posix_macos.rs",
        1,
        "the targets, on macOS: `POSIX_SPAWN_CLOEXEC_DEFAULT` is the kernel's version of it",
    ),
    (
        "crates/proc/src/process_supervisor/mod.rs",
        1,
        "the supervisor: `POSIX_SPAWN_CLOEXEC_DEFAULT` is the kernel's version of it",
    ),
    (
        "crates/proc/src/process_supervisor/server.rs",
        2,
        "`umount` and `fusermount3`, run by the supervisor once heph is gone: one \
         thread, and none of heph's descriptors",
    ),
    (
        "crates/selfupdate/src/lib.rs",
        1,
        "replaces heph (`exec`): no child, and what the caller passed goes along",
    ),
    (
        "crates/bench/src/main.rs",
        1,
        "the benchmark tool, not heph",
    ),
    (
        "crates/bench/src/dist.rs",
        2,
        "the benchmark tool, not heph",
    ),
    (
        "crates/bench-corpus/src/lib.rs",
        2,
        "the benchmark tool, not heph",
    ),
    (
        "crates/tls-testkit/src/lib.rs",
        1,
        "runs a test again in a child process; only tests use this crate",
    ),
    (
        "tools/protogen/src/descriptor.rs",
        1,
        "`buf`, for the generator of the protocol's code, not heph",
    ),
    (
        "tools/protogen/src/seal.rs",
        1,
        "`git`, for the generator of the protocol's code, not heph",
    ),
    (
        "tools/comment-check/src/main.rs",
        1,
        "`git`, for a step of `lint`, not heph",
    ),
];

/// The code of `text` that a build without tests has: no comments, no contents
/// of literals, and nothing under a `#[cfg(..)]` that only tests satisfy.
fn production_code(text: &str) -> String {
    let tokens: TokenStream = text.parse().expect("split a source file into tokens");
    let mut out = String::new();
    push_production(tokens, &mut out);
    out
}

fn push_production(tokens: TokenStream, out: &mut String) {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                if let Some(attribute) = next_bracketed(&mut tokens)
                    && only_in_tests(attribute)
                {
                    skip_item(&mut tokens);
                }
            }
            TokenTree::Punct(p) => out.push(p.as_char()),
            TokenTree::Ident(ident) => {
                // Two words in a row are two words.
                if out.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                    out.push(' ');
                }
                out.push_str(&ident.to_string());
            }
            TokenTree::Literal(_) => out.push_str("\"\""),
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}\n"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                out.push_str(open);
                push_production(group.stream(), out);
                out.push_str(close);
            }
        }
    }
}

/// The contents of the `[..]` that comes next, if one does.
fn next_bracketed(tokens: &mut Peekable<IntoIter>) -> Option<TokenStream> {
    match tokens.peek() {
        Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Bracket => {
            let contents = group.stream();
            tokens.next();
            Some(contents)
        }
        _ => None,
    }
}

/// Whether an attribute is a `cfg` that no build without tests satisfies.
fn only_in_tests(attribute: TokenStream) -> bool {
    let mut tokens = attribute.into_iter();
    match (tokens.next(), tokens.next()) {
        (Some(TokenTree::Ident(name)), Some(TokenTree::Group(predicate))) if name == "cfg" => {
            needs_tests(&predicate.stream().into_iter().collect::<Vec<_>>())
        }
        _ => false,
    }
}

/// `any(unix, test)` holds without tests, `all(unix, test)` does not.
fn needs_tests(predicate: &[TokenTree]) -> bool {
    let parts = |group: &Group| {
        let tokens: Vec<TokenTree> = group.stream().into_iter().collect();
        tokens
            .split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
            .filter(|part| !part.is_empty())
            .map(needs_tests)
            .collect::<Vec<_>>()
    };
    match predicate {
        [TokenTree::Ident(name)] => name == "test" || name == "doctest",
        [TokenTree::Ident(name), _, TokenTree::Literal(value)] => {
            name == "feature" && value.to_string() == "\"test-support\""
        }
        [TokenTree::Ident(name), TokenTree::Group(group)] if name == "all" => {
            parts(group).contains(&true)
        }
        [TokenTree::Ident(name), TokenTree::Group(group)] if name == "any" => {
            !parts(group).contains(&false)
        }
        _ => false,
    }
}

/// Skip what an attribute is on: an item, a statement, a field or a match arm.
///
/// It ends at a `;`, at the first `{..}`, or with the group it is in. Anything
/// that is not an item also ends at a `,`. That can be too early
/// (`A { b } => ..`, `HashMap<K, V>`), but never too late. Too early counts the
/// rest of a test's code and fails the gate. Too late would hide a command.
fn skip_item(tokens: &mut Peekable<IntoIter>) {
    while matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '#') {
        tokens.next();
        next_bracketed(tokens);
    }
    if matches!(tokens.peek(), Some(TokenTree::Ident(i)) if i == "pub") {
        tokens.next();
        if matches!(tokens.peek(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
        {
            tokens.next();
        }
    }
    let is_item = matches!(tokens.peek(), Some(TokenTree::Ident(i)) if ITEMS.contains(&i.to_string().as_str()));
    for token in tokens.by_ref() {
        match token {
            TokenTree::Punct(p) if p.as_char() == ';' => return,
            TokenTree::Punct(p) if p.as_char() == ',' && !is_item => return,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => return,
            _ => {}
        }
    }
}

/// What starts an item, in which a `,` outside of any bracket is one of its
/// generics.
const ITEMS: &[&str] = &[
    "async", "const", "enum", "extern", "fn", "impl", "let", "mod", "static", "struct", "trait",
    "type", "unsafe", "use",
];

/// The process commands built in `code`: `Command::new` of std or tokio, not
/// clap's and not a type whose name ends in `Command`.
fn commands(code: &str) -> usize {
    let built = code
        .match_indices("Command::new(")
        .filter(|(at, _)| {
            let before = code.get(..*at).unwrap_or_default();
            !before.ends_with("clap::")
                && !before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
        })
        .count();
    let calls = ["libc::posix_spawn(", "libc::posix_spawnp(", "libc::fork("];
    let called: usize = calls.iter().map(|call| code.matches(call).count()).sum();
    built + called
}

fn marked(code: &str) -> usize {
    code.matches("descriptors::pass_only_stdio(").count()
        + code
            .matches("descriptors::pass_only_stdio_detached(")
            .count()
}

fn is_test_file(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == "tests")
        || rel
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == "tests" || s.ends_with("_tests"))
}

#[test]
fn every_child_is_given_only_its_own_descriptors() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for member in workspace_members(&manifest) {
        rust_files(&root.join(member).join("src"), &mut files);
    }

    let mut total = 0;
    let mut unmarked: BTreeMap<String, usize> = BTreeMap::new();
    for file in files {
        let rel = file.strip_prefix(&root).unwrap_or(&file);
        if is_test_file(rel) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read a source file");
        let code = production_code(&text);
        total += marked(&code);
        let left = commands(&code).saturating_sub(marked(&code));
        if left > 0 {
            unmarked.insert(rel.display().to_string(), left);
        }
    }
    assert!(
        total >= 5,
        "found {total} marked spawns: this gate reads nothing"
    );

    let listed: BTreeMap<String, usize> = UNMARKED
        .iter()
        .map(|(file, n, _)| ((*file).to_string(), *n))
        .collect();
    assert_eq!(
        unmarked, listed,
        "left: how many commands each file starts without \
         `hproc::descriptors::pass_only_stdio`; right: how many it may (`UNMARKED`).\n\
         Go through `hexecrunner`, or call `pass_only_stdio(&mut cmd)` right before \
         the spawn (`pass_only_stdio_detached` for a child that outlives heph). If \
         neither applies, list the file with the reason."
    );
}

#[test]
fn only_production_commands_are_counted() {
    let text = r#"
fn a() {
    let c = std::process::Command::new("x"); // Command::new("no")
    crate::descriptors::pass_only_stdio(&mut c);
    clap::Command::new("no");
    ForegroundCommand::new("no");
}

#[cfg(test)]
mod testfs;

#[cfg(test)]
#[expect(clippy::panic, reason = "a test")]
mod tests {
    fn b() {
        Command::new("no");
    }
}

fn c() {
    Command::new("y");
}
"#;
    let code = production_code(text);
    assert_eq!((commands(&code), marked(&code)), (2, 1), "{code}");
}

/// `#[cfg(test)]` on something that is not an item hides only that, not what
/// comes after it. Each case has one production command, right after the test
/// code.
#[test]
fn test_code_ends_where_its_item_does() {
    for text in [
        // A field, and the value given to it.
        r#"struct S {
            #[cfg(test)]
            pub(crate) hook: Option<Hook>,
            child: Child,
        }
        impl S {
            fn a() -> S {
                S {
                    #[cfg(test)]
                    hook: Command::new("no"),
                    child: Command::new("y"),
                }
            }
        }"#,
        // A match arm, with and without braces.
        r#"match x {
            #[cfg(test)]
            Kind::A => Command::new("no"),
            #[cfg(test)]
            Kind::B => { Command::new("no") }
            Kind::C => { Command::new("y") }
        }"#,
        // A statement, a parameter, the last field.
        r#"fn a(#[cfg(test)] hook: Hook, b: B) {
            #[cfg(test)]
            hook(Command::new("no"));
            Command::new("y");
            S { b, #[cfg(test)] hook }
        }"#,
        // Items of one line, and one whose signature has commas and braces.
        r#"#[cfg(test)]
        pub(crate) type Hooks = HashMap<String, Hook>;
        #[cfg(all(test, unix))]
        #[expect(clippy::panic, reason = "a test")]
        fn b<A, B>(a: A) -> Vec<(A, B)> { "}"; '{'; Command::new("no") }
        fn c() { Command::new("y") }"#,
        // Not only in tests.
        r#"#[cfg(any(unix, test))]
        fn a() { Command::new("y") }
        #[cfg(any(test, feature = "test-support"))]
        fn b() { Command::new("no") }"#,
        r#"#[cfg(not(test))]
        fn a() { Command::new("y") }"#,
    ] {
        let code = production_code(text);
        assert_eq!(commands(&code), 1, "{text}\n\nread as\n\n{code}");
    }
}
