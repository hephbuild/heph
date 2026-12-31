//! Whether two versions of a file differ in comments alone.
//!
//! The text of a string and the name of a function may differ too. They are reported, for a
//! reader to judge. White space is not compared, nor a comma before a closing bracket, because a
//! formatter moves both when a comment goes.

use crate::lex::{Kind, Lang, Token, lex};

/// Something that differs, by its line in the new version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub line: usize,
    pub old: String,
    pub new: String,
}

/// The strings and function names that differ, or the first difference in the code.
pub fn compare(old: &str, new: &str, lang: Lang) -> Result<Vec<Change>, Change> {
    let old = code(old, lang);
    let new = code(new, lang);
    let mut texts = Vec::new();
    let mut before: Option<&Token> = None;
    for at in 0..old.len().max(new.len()) {
        let (a, b) = (old.get(at), new.get(at));
        let same = matches!((a, b), (Some(a), Some(b)) if a.kind == b.kind && a.text == b.text);
        if !same {
            let change = Change {
                line: b.or(new.last()).map_or(1, |t| t.line),
                old: a.map_or_else(|| "nothing".to_owned(), |t| t.text.clone()),
                new: b.map_or_else(|| "nothing".to_owned(), |t| t.text.clone()),
            };
            let kinds = (a.map(|t| t.kind), b.map(|t| t.kind));
            let named = before.is_some_and(|t| t.text == "fn" || t.text == "func");
            match kinds {
                (Some(Kind::Str), Some(Kind::Str)) => texts.push(change),
                (Some(Kind::Word), Some(Kind::Word)) if named => texts.push(change),
                _ => return Err(change),
            }
        }
        before = b;
    }
    Ok(texts)
}

/// The tokens that a compiler or a tool reads.
fn code(text: &str, lang: Lang) -> Vec<Token> {
    let tokens = lex(text, lang);
    let mut code: Vec<Token> = Vec::with_capacity(tokens.len());
    // The comments since the last code. Go hands those above `import "C"` to the C compiler.
    let mut comments: Vec<Token> = Vec::new();
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        if token.kind == Kind::Comment {
            if lang != Lang::Hash && is_directive(&token.text) {
                code.push(token);
            } else {
                comments.push(token);
            }
            continue;
        }
        let cgo = lang == Lang::Go
            && token.text == "import"
            && tokens.peek().is_some_and(|next| next.text == "\"C\"");
        if cgo {
            code.append(&mut comments);
        }
        comments.clear();
        if lang != Lang::Hash
            && matches!(token.text.as_str(), ")" | "]" | "}")
            && code.last().is_some_and(|last| last.text == ",")
        {
            code.pop();
        }
        code.push(token);
    }
    code
}

/// A comment that a tool reads.
fn is_directive(comment: &str) -> bool {
    [
        "//go:",
        "//export ",
        "//line ",
        "//nolint",
        "// +build",
        "// Output:",
        "// want ",
    ]
    .iter()
    .any(|directive| comment.starts_with(directive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_comments_differ() {
        for (old, new) in [
            ("/// a\nfn f() {}", "/// b\n/// c\nfn f() {}"),
            ("let a = [\n    // x\n    1,\n];", "let a = [1];"),
            ("a(); // x\nb();", "a();\nb();"),
        ] {
            assert_eq!(compare(old, new, Lang::Rust), Ok(vec![]), "{old}");
        }
        assert_eq!(compare("# a\nb: 1\n", "b: 1\n", Lang::Hash), Ok(vec![]));
    }

    #[test]
    fn code_differs() {
        for (old, new) in [
            ("a(); // x", "// x a();"),
            ("let a = 1;", "let a = 2;"),
            ("let ab = 1;", "let a b = 1;"),
            ("f();", "f(); g();"),
            ("f(); g();", "f();"),
            ("#[doc = \"a\"] fn f() {}", "fn f() {}"),
        ] {
            assert!(compare(old, new, Lang::Rust).is_err(), "{old}");
        }
        compare("a: 1 # x\n", "a: 1\n", Lang::Hash).expect_err("a comment after code");
    }

    #[test]
    fn a_string_and_a_function_name_are_reported() {
        let old = "fn the_d15_file() { ok(\"kept (D8)\") }";
        let new = "fn the_file() { ok(\"kept\") }";
        let texts = compare(old, new, Lang::Rust).expect("same code");
        assert_eq!(texts.len(), 2, "{texts:?}");
        compare("the_d15_file()", "the_file()", Lang::Rust).expect_err("a call");
    }

    #[test]
    fn a_comment_that_a_tool_reads_is_code() {
        for (old, new) in [
            ("//go:build linux\npackage a", "package a"),
            ("x() // want \"a\"", "x()"),
            (
                "// #include <a.h>\nimport \"C\"",
                "// #include <b.h>\nimport \"C\"",
            ),
        ] {
            assert!(compare(old, new, Lang::Go).is_err(), "{old}");
        }
        assert_eq!(
            compare("// a\nimport \"fmt\"", "import \"fmt\"", Lang::Go),
            Ok(vec![])
        );
    }
}
