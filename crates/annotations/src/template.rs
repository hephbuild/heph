//! `{placeholder}` strings: parsed once at schema check, filled in by the
//! resolver, never by `heph run` (I5).
//!
//! `{{` and `}}` are literal braces; a lone `{` or `}` is refused. `{port}` is
//! the one placeholder the resolver leaves in place: a string holding it may
//! hold no other placeholder and no `{{` / `}}`, so every `{port}` in a
//! rendered slot is the port, and a literal `{port}` that came from `{{port}}`
//! or from a symbol's name is never in a slot (D24).

use anyhow::bail;
use std::collections::HashSet;
use std::fmt;

/// The cap on `{file_symbols_re}`'s value, the same on every platform (D18).
pub const FILE_SYMBOLS_RE_CAP: usize = 32 * 1024;

/// A placeholder heph knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placeholder {
    /// The file's path relative to the target's package: the path `files`
    /// matched, and the one a target with `workdir = "tree_package"` opens.
    File,
    /// The file's package directory, workspace-relative (`.` for the root
    /// package).
    PackageDir,
    /// The workspace root, absolute.
    Workspace,
    /// One symbol's name, verbatim.
    Symbol,
    /// One symbol's name with regex metacharacters escaped ([`escape_symbol_re`]).
    SymbolRe,
    /// Every distinct symbol of the file, escaped, joined with `|`.
    FileSymbolsRe,
    /// The debug port; filled by the editor, in the row's `port_slots` only.
    Port,
}

impl Placeholder {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "file" => Self::File,
            "package_dir" => Self::PackageDir,
            "workspace" => Self::Workspace,
            "symbol" => Self::Symbol,
            "symbol_re" => Self::SymbolRe,
            "file_symbols_re" => Self::FileSymbolsRe,
            "port" => Self::Port,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::PackageDir => "package_dir",
            Self::Workspace => "workspace",
            Self::Symbol => "symbol",
            Self::SymbolRe => "symbol_re",
            Self::FileSymbolsRe => "file_symbols_re",
            Self::Port => "port",
        }
    }
}

impl fmt::Display for Placeholder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{{}}}", self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Lit(String),
    Ph(Placeholder),
}

/// Where a template string sits in an entry, which decides the placeholders
/// it may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Site {
    /// `args`: a file-level click.
    FileArgs,
    /// `symbols.args`: a click on one symbol.
    SymbolArgs,
    /// An `env` value, for either click.
    Env,
    /// `debug.path_map`'s `from` / `to`.
    PathMap,
}

/// A parsed template string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pieces: Vec<Piece>,
    /// Whether the source wrote `{{` or `}}`.
    escaped: bool,
    source: String,
}

impl Template {
    /// Parse `s`. Refuses a lone `{` or `}` and an unknown placeholder.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        let mut pieces = Vec::new();
        let mut lit = String::new();
        let mut escaped = false;
        let mut chars = s.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match c {
                '{' if chars.peek().is_some_and(|&(_, n)| n == '{') => {
                    chars.next();
                    escaped = true;
                    lit.push('{');
                }
                '}' if chars.peek().is_some_and(|&(_, n)| n == '}') => {
                    chars.next();
                    escaped = true;
                    lit.push('}');
                }
                '{' => {
                    let mut name = String::new();
                    let mut closed = false;
                    while let Some(&(_, n)) = chars.peek() {
                        if n == '}' {
                            chars.next();
                            closed = true;
                            break;
                        }
                        if !(n.is_ascii_alphanumeric() || n == '_') {
                            break;
                        }
                        name.push(n);
                        chars.next();
                    }
                    if !closed {
                        bail!(
                            "a lone `{{` at byte {at} in {s:?}: write `{{{{` for a literal brace"
                        );
                    }
                    let Some(ph) = Placeholder::from_name(&name) else {
                        bail!(
                            "unknown placeholder `{{{name}}}` in {s:?} (known: {{file}}, \
                             {{package_dir}}, {{workspace}}, {{symbol}}, {{symbol_re}}, \
                             {{file_symbols_re}}, {{port}}; write `{{{{` for a literal brace)"
                        );
                    };
                    if !lit.is_empty() {
                        pieces.push(Piece::Lit(std::mem::take(&mut lit)));
                    }
                    pieces.push(Piece::Ph(ph));
                }
                '}' => bail!("a lone `}}` at byte {at} in {s:?}: write `}}}}` for a literal brace"),
                c => lit.push(c),
            }
        }
        if !lit.is_empty() {
            pieces.push(Piece::Lit(lit));
        }
        Ok(Self {
            pieces,
            escaped,
            source: s.to_string(),
        })
    }

    /// The string as written.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The placeholders it holds, in order.
    pub fn placeholders(&self) -> impl Iterator<Item = Placeholder> + '_ {
        self.pieces.iter().filter_map(|p| match p {
            Piece::Ph(ph) => Some(*ph),
            Piece::Lit(_) => None,
        })
    }

    /// Whether it holds `{port}`: its rendered element is a port slot.
    pub fn has_port(&self) -> bool {
        self.placeholders().any(|p| p == Placeholder::Port)
    }

    /// The schema's placement rules for a template at `site`. `has_pattern`:
    /// the entry has `symbols.pattern`; `stdio`: its debug transport is stdio.
    pub(crate) fn check(&self, site: Site, has_pattern: bool, stdio: bool) -> anyhow::Result<()> {
        for ph in self.placeholders() {
            match (ph, site) {
                (Placeholder::Port, Site::PathMap) => {
                    bail!("`{{port}}` is not allowed in `debug.path_map`")
                }
                (Placeholder::Port, _) if stdio => {
                    bail!("`{{port}}` is not allowed with `debug.transport = \"stdio\"`")
                }
                (Placeholder::Symbol | Placeholder::SymbolRe, s) if s != Site::SymbolArgs => {
                    bail!("`{ph}` is allowed only in `symbols.args`")
                }
                (Placeholder::FileSymbolsRe, s) if s != Site::FileArgs => {
                    bail!("`{ph}` is allowed only in file-level `args`")
                }
                (Placeholder::FileSymbolsRe, _) if !has_pattern => {
                    bail!("`{ph}` needs `symbols.pattern`")
                }
                _ => {}
            }
        }
        if self.has_port() && (self.escaped || self.placeholders().count() > 1) {
            bail!(
                "a string holding `{{port}}` may hold no other placeholder and no `{{{{` or \
                 `}}}}`: {:?}",
                self.source
            );
        }
        Ok(())
    }

    /// Fill every placeholder but `{port}`, which stays the literal `{port}`.
    /// A placeholder `vars` has no value for is an error, never an empty
    /// string: the schema keeps each one where its value exists.
    pub fn render(&self, vars: &Vars<'_>) -> anyhow::Result<Rendered> {
        let mut text = String::new();
        for piece in &self.pieces {
            let value = match piece {
                Piece::Lit(l) => l.as_str(),
                Piece::Ph(Placeholder::File) => vars.file,
                Piece::Ph(Placeholder::PackageDir) => vars.package_dir,
                Piece::Ph(Placeholder::Workspace) => vars.workspace,
                Piece::Ph(Placeholder::Port) => "{port}",
                Piece::Ph(ph @ Placeholder::Symbol) => vars.symbol.ok_or_else(|| missing(*ph))?,
                Piece::Ph(Placeholder::SymbolRe) => {
                    let symbol = vars.symbol.ok_or_else(|| missing(Placeholder::SymbolRe))?;
                    text.push_str(&escape_symbol_re(symbol));
                    continue;
                }
                Piece::Ph(ph @ Placeholder::FileSymbolsRe) => {
                    vars.file_symbols_re.ok_or_else(|| missing(*ph))?
                }
            };
            text.push_str(value);
        }
        Ok(Rendered {
            text,
            port_slot: self.has_port(),
        })
    }
}

fn missing(ph: Placeholder) -> anyhow::Error {
    anyhow::anyhow!("no value for `{ph}` here")
}

/// The values the resolver fills in.
#[derive(Debug, Clone, Copy, Default)]
pub struct Vars<'a> {
    pub file: &'a str,
    pub package_dir: &'a str,
    pub workspace: &'a str,
    /// Set for a symbol click.
    pub symbol: Option<&'a str>,
    /// Set for a file-level click whose entry has `symbols.pattern`.
    pub file_symbols_re: Option<&'a str>,
}

/// A rendered template string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    /// It holds the editor's `{port}`: its `command` element is a port slot.
    pub port_slot: bool,
}

/// `s` with `\ . + * ? ( ) | [ ] { } ^ $` escaped, and nothing else — not
/// `regex::escape`, which also escapes `-`, `#`, `~`, which other runners'
/// regex engines may reject.
pub fn escape_symbol_re(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `{file_symbols_re}`'s value, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSymbolsRe {
    /// The pattern found no symbol: the file-level button is omitted.
    NoSymbols,
    /// The joined value is over [`FILE_SYMBOLS_RE_CAP`] bytes: the button is
    /// omitted, never run with a partial regex.
    TooLong {
        cap: usize,
    },
    Value(String),
}

/// Every distinct name, in first-seen order, escaped and joined with `|`.
pub fn file_symbols_re<'a>(names: impl IntoIterator<Item = &'a str>) -> FileSymbolsRe {
    let mut seen = HashSet::new();
    let mut out = String::new();
    for name in names {
        if !seen.insert(name) {
            continue;
        }
        if !out.is_empty() {
            out.push('|');
        }
        out.push_str(&escape_symbol_re(name));
        if out.len() > FILE_SYMBOLS_RE_CAP {
            return FileSymbolsRe::TooLong {
                cap: FILE_SYMBOLS_RE_CAP,
            };
        }
    }
    if seen.is_empty() {
        FileSymbolsRe::NoSymbols
    } else {
        FileSymbolsRe::Value(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars<'a>() -> Vars<'a> {
        Vars {
            file: "my dir/été.go",
            package_dir: "my dir",
            workspace: "/w s",
            symbol: None,
            file_symbols_re: None,
        }
    }

    #[test]
    fn fills_paths_verbatim() {
        let t = Template::parse("{workspace}/{file}").unwrap();
        let r = t.render(&vars()).unwrap();
        assert_eq!(r.text, "/w s/my dir/été.go");
        assert!(!r.port_slot);
        let t = Template::parse("{package_dir}").unwrap();
        assert_eq!(t.render(&vars()).unwrap().text, "my dir");
    }

    #[test]
    fn symbol_re_escapes_only_the_listed_metacharacters() {
        assert_eq!(escape_symbol_re("adds 1 + 2 (x)"), r"adds 1 \+ 2 \(x\)");
        assert_eq!(escape_symbol_re("a-b#c~d"), "a-b#c~d");
        assert_eq!(
            escape_symbol_re(r"\.+*?()|[]{}^$"),
            r"\\\.\+\*\?\(\)\|\[\]\{\}\^\$"
        );
        let t = Template::parse("^{symbol_re}$").unwrap();
        let v = Vars {
            symbol: Some("adds 1 + 2 (x)"),
            ..vars()
        };
        assert_eq!(t.render(&v).unwrap().text, r"^adds 1 \+ 2 \(x\)$");
        let t = Template::parse("{symbol}").unwrap();
        assert_eq!(t.render(&v).unwrap().text, "adds 1 + 2 (x)");
    }

    #[test]
    fn port_stays_literal_and_marks_a_slot() {
        let r = Template::parse("--listen=127.0.0.1:{port}")
            .unwrap()
            .render(&vars())
            .unwrap();
        assert_eq!(r.text, "--listen=127.0.0.1:{port}");
        assert!(r.port_slot);
    }

    #[test]
    fn escaped_port_is_literal_text_not_a_slot() {
        let r = Template::parse("{{port}}")
            .unwrap()
            .render(&vars())
            .unwrap();
        assert_eq!(r.text, "{port}");
        assert!(!r.port_slot);
        // A symbol whose name holds `{port}` stays literal too.
        let v = Vars {
            symbol: Some("x{port}"),
            ..vars()
        };
        let r = Template::parse("{symbol}").unwrap().render(&v).unwrap();
        assert_eq!(r.text, "x{port}");
        assert!(!r.port_slot);
    }

    #[test]
    fn lone_braces_and_unknown_placeholders_are_refused() {
        for bad in ["{", "}", "a{b", "a}b", "{file", "{a b}", "x}y{"] {
            let err = Template::parse(bad).expect_err(bad);
            assert!(format!("{err}").contains("lone"), "{bad}: {err}");
        }
        let err = Template::parse("{nope}").expect_err("unknown");
        assert!(
            format!("{err}").contains("unknown placeholder `{nope}`"),
            "{err}"
        );
        let err = Template::parse("{}").expect_err("empty");
        assert!(format!("{err}").contains("unknown placeholder"), "{err}");
        assert_eq!(
            Template::parse("{{}}")
                .unwrap()
                .render(&vars())
                .unwrap()
                .text,
            "{}"
        );
    }

    #[test]
    fn placement_rules() {
        let check = |s: &str, site, pat, stdio| Template::parse(s).unwrap().check(site, pat, stdio);
        assert!(check("{symbol}", Site::FileArgs, true, false).is_err());
        assert!(check("{symbol_re}", Site::FileArgs, true, false).is_err());
        check("{symbol}", Site::SymbolArgs, true, false).unwrap();
        assert!(check("{file_symbols_re}", Site::SymbolArgs, true, false).is_err());
        assert!(check("{file_symbols_re}", Site::FileArgs, false, false).is_err());
        check("{file_symbols_re}", Site::FileArgs, true, false).unwrap();
        assert!(check("{port}", Site::PathMap, false, false).is_err());
        assert!(check("{port}", Site::FileArgs, false, true).is_err());
        check("{port}", Site::Env, false, false).unwrap();
        assert!(check("{port}{symbol}", Site::SymbolArgs, true, false).is_err());
        assert!(check("{{{port}", Site::FileArgs, false, false).is_err());
        assert!(check("{port}}}", Site::FileArgs, false, false).is_err());
        assert!(check("{symbol}", Site::Env, true, false).is_err());
    }

    #[test]
    fn file_symbols_re_dedups_and_caps() {
        assert_eq!(file_symbols_re([]), FileSymbolsRe::NoSymbols);
        assert_eq!(
            file_symbols_re(["TestA", "Test.B", "TestA"]),
            FileSymbolsRe::Value(r"TestA|Test\.B".to_string())
        );
        let long = "x".repeat(1024);
        let names: Vec<String> = (0..40).map(|i| format!("{long}{i}")).collect();
        assert_eq!(
            file_symbols_re(names.iter().map(String::as_str)),
            FileSymbolsRe::TooLong {
                cap: FILE_SYMBOLS_RE_CAP
            }
        );
    }

    #[test]
    fn missing_value_is_an_error_not_empty() {
        let err = Template::parse("{symbol}")
            .unwrap()
            .render(&vars())
            .expect_err("no symbol");
        assert!(format!("{err}").contains("{symbol}"), "{err}");
    }
}
