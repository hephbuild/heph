//! Splits a source file into words, punctuation, strings and comments. It knows only as much of
//! each language as it takes to tell a comment from code.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Go,
    /// C, C++ headers and protobuf.
    C,
    /// `#` starts a comment, and only a comment on a line of its own is seen. After code it takes
    /// a parser to tell one from a string.
    Hash,
}

impl Lang {
    pub fn of(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next()?;
        if name == "BUILD" {
            return Some(Self::Hash);
        }
        let (_, extension) = name.rsplit_once('.')?;
        match extension {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "c" | "h" | "proto" => Some(Self::C),
            "nix" | "sh" | "toml" | "yml" | "yaml" | "py" | "bzl" | "BUILD" | "hephconfig"
            | "hephconfig2" => Some(Self::Hash),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Word,
    Punct,
    Str,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    /// Where it starts, from 1.
    pub line: usize,
    pub text: String,
}

pub fn lex(text: &str, lang: Lang) -> Vec<Token> {
    match lang {
        Lang::Hash => hash(text),
        Lang::Rust | Lang::Go | Lang::C => {
            let mut lexer = Lexer {
                chars: text.chars().collect(),
                at: 0,
                line: 1,
                lang,
                tokens: Vec::new(),
            };
            lexer.run();
            lexer.tokens
        }
    }
}

/// Each line is one token.
fn hash(text: &str) -> Vec<Token> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(at, line)| {
            let comment = line.trim_start().starts_with('#') && !line.starts_with("#!");
            Token {
                kind: if comment { Kind::Comment } else { Kind::Word },
                line: at + 1,
                text: line.trim_end().to_owned(),
            }
        })
        .collect()
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    line: usize,
    lang: Lang,
    tokens: Vec<Token>,
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn run(&mut self) {
        while let Some(c) = self.peek(0) {
            if c.is_whitespace() {
                self.take(1);
                continue;
            }
            let (kind, len) = self.next(c);
            let line = self.line;
            let text = self.take(len);
            self.tokens.push(Token { kind, line, text });
        }
    }

    fn take(&mut self, len: usize) -> String {
        let end = (self.at + len).min(self.chars.len());
        let text: String = self
            .chars
            .get(self.at..end)
            .unwrap_or_default()
            .iter()
            .collect();
        self.line += text.matches('\n').count();
        self.at = end;
        text
    }

    /// The kind and the length of what starts with `c`.
    fn next(&self, c: char) -> (Kind, usize) {
        match c {
            '/' if self.peek(1) == Some('/') => (Kind::Comment, self.until_newline()),
            '/' if self.peek(1) == Some('*') => (Kind::Comment, self.block_comment()),
            '"' => (Kind::Str, self.quoted(0, '"')),
            '`' if self.lang == Lang::Go => (Kind::Str, self.raw_until(1, "`")),
            '\'' if self.lang == Lang::Rust && !self.is_char() => (Kind::Punct, 1),
            '\'' => (Kind::Str, self.quoted(0, '\'')),
            c if is_word(c) => {
                let word = (0..)
                    .take_while(|n| self.peek(*n).is_some_and(is_word))
                    .count();
                match self.prefixed_string(word) {
                    Some(len) => (Kind::Str, len),
                    None => (Kind::Word, word),
                }
            }
            _ => (Kind::Punct, 1),
        }
    }

    /// The length of a Rust string that a word of `word` characters introduces: `b""`, `r#""#`.
    fn prefixed_string(&self, word: usize) -> Option<usize> {
        if self.lang != Lang::Rust {
            return None;
        }
        let prefix: String = (0..word).filter_map(|n| self.peek(n)).collect();
        match prefix.as_str() {
            "b" if self.peek(1) == Some('\'') => Some(self.quoted(1, '\'')),
            "b" | "c" if self.peek(1) == Some('"') => Some(self.quoted(1, '"')),
            "r" | "br" | "cr" => {
                let hashes = (word..).take_while(|n| self.peek(*n) == Some('#')).count();
                let open = word + hashes;
                (self.peek(open) == Some('"'))
                    .then(|| self.raw_until(open + 1, &format!("\"{}", "#".repeat(hashes))))
            }
            _ => None,
        }
    }

    /// Whether the quote here opens a character and not a lifetime.
    fn is_char(&self) -> bool {
        self.peek(1) == Some('\\') || self.peek(2) == Some('\'')
    }

    fn until_newline(&self) -> usize {
        (0..)
            .take_while(|n| self.peek(*n).is_some_and(|c| c != '\n'))
            .count()
    }

    /// Rust nests block comments, C and Go do not.
    fn block_comment(&self) -> usize {
        let mut depth = 1usize;
        let mut n = 2;
        while self.peek(n).is_some() {
            match (self.peek(n), self.peek(n + 1)) {
                (Some('*'), Some('/')) => {
                    depth -= 1;
                    n += 2;
                    if depth == 0 {
                        break;
                    }
                }
                (Some('/'), Some('*')) if self.lang == Lang::Rust => {
                    depth += 1;
                    n += 2;
                }
                _ => n += 1,
            }
        }
        n
    }

    /// The length up to the closing `quote` of a string that opens at `open`.
    fn quoted(&self, open: usize, quote: char) -> usize {
        let mut n = open + 1;
        while let Some(c) = self.peek(n) {
            n += match c {
                '\\' => 2,
                c if c == quote => return n + 1,
                _ => 1,
            };
        }
        n
    }

    /// The length through `end`, looked for from `from` on.
    fn raw_until(&self, from: usize, end: &str) -> usize {
        let mut n = from;
        while self.peek(n).is_some() {
            if end
                .chars()
                .enumerate()
                .all(|(i, c)| self.peek(n + i) == Some(c))
            {
                return n + end.chars().count();
            }
            n += 1;
        }
        n
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comments(text: &str, lang: Lang) -> Vec<(usize, String)> {
        lex(text, lang)
            .into_iter()
            .filter(|t| t.kind == Kind::Comment)
            .map(|t| (t.line, t.text))
            .collect()
    }

    #[test]
    fn files_of_heph_are_read_by_name() {
        for path in [
            "BUILD",
            "example/fmt/BUILD",
            "a/go_variant.BUILD",
            "a/rules.bzl",
            "example/.hephconfig2",
        ] {
            assert_eq!(Lang::of(path), Some(Lang::Hash), "{path}");
        }
        for path in ["BUILD/data", "a.b/REBUILD", "a/BUILDER"] {
            assert_eq!(Lang::of(path), None, "{path}");
        }
    }

    #[test]
    fn a_string_that_looks_like_a_comment_is_code() {
        for code in [
            r##"let a = "// no";"##,
            r##"let a = r"\"; let b = "// no";"##,
            r###"let a = r#"" // no"#;"###,
            r##"let a = b"// no";"##,
            r##"let a = "\" // no";"##,
            r##"let a = '"'; let b = "// no";"##,
            r##"let a = '\''; let b = "// no";"##,
            r##"let a = b'"'; let b = "// no";"##,
        ] {
            assert_eq!(comments(code, Lang::Rust), [], "{code}");
        }
        assert_eq!(comments("a := `\n// no\\`", Lang::Go), []);
        assert_eq!(comments("a := '\"' + \"// no\"", Lang::Go), []);
    }

    #[test]
    fn a_comment_behind_code_that_looks_like_a_string_is_found() {
        for code in [
            "fn f<'a>(x: &'a str) {} // yes",
            "let r#type = 1; // yes",
            "/* a /* b */ c */ // yes",
            "let é = 'é'; // yes",
        ] {
            let found = comments(code, Lang::Rust);
            assert_eq!(
                found.last().map(|(_, t)| t.as_str()),
                Some("// yes"),
                "{code}"
            );
        }
    }

    #[test]
    fn a_comment_has_its_line() {
        let text = "let a = \"\n\n\";\n/* b\n*/\n/// c\n";
        assert_eq!(
            comments(text, Lang::Rust),
            [(4, "/* b\n*/".to_owned()), (6, "/// c".to_owned())]
        );
    }

    #[test]
    fn a_hash_after_code_is_not_a_comment() {
        let text = "#!/bin/sh\n# yes\necho '# no' # not seen\n";
        assert_eq!(comments(text, Lang::Hash), [(2, "# yes".to_owned())]);
    }

    #[test]
    fn an_unfinished_text_ends() {
        for text in ["", "\"", "'", "/*", "r#\"", "b'", "\"\\", "/"] {
            lex(text, Lang::Rust);
            lex(text, Lang::Go);
        }
    }
}
