//! Bind templates: how a match becomes a param's value (D7).
//!
//! | Placeholder | Value |
//! | --- | --- |
//! | `{file}` | the file's on-disk path relative to the declaring package |
//! | `{symbol}` | this match's capture |
//! | `{symbols}` | every capture in the file, in order, deduplicated, joined with `\|` |
//! | `{symbol\|re}`, `{symbols\|re}` | the same, each capture regex-escaped |
//! | `{{`, `}}` | a literal brace |
//!
//! There is no `{line}`, so a line never reaches an address or a hash.

use hmodel::htaddr::{InvalidParamValue, ParamValue, ParamValueRule};
use std::fmt;
use std::sync::Arc;

/// One part of a template.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Part {
    Literal(Arc<str>),
    File,
    Symbol { re: bool },
    Symbols { re: bool },
}

/// A parsed bind template.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BindTemplate {
    source: Arc<str>,
    parts: Arc<[Part]>,
}

/// The rule a template broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateRule {
    /// Empty, so every value it renders is empty.
    Empty,
    /// A `{` with no `}`.
    Unclosed,
    /// A `}` that closes nothing; a literal one is `}}`.
    StrayBrace,
    /// A placeholder other than `file`, `symbol`, `symbols`, `symbol|re` and
    /// `symbols|re`.
    UnknownPlaceholder(String),
    /// Literal text that no rendered value may hold, or a leading `-`: every
    /// value it renders would be refused.
    Literal(ParamValueRule),
}

impl fmt::Display for TemplateRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("is empty"),
            Self::Unclosed => f.write_str("has a `{` with no `}`; a literal `{` is `{{`"),
            Self::StrayBrace => f.write_str("has a `}` that closes nothing; a literal `}` is `}}`"),
            Self::UnknownPlaceholder(p) => write!(
                f,
                "has an unknown placeholder `{{{}}}`; valid ones are {{file}}, {{symbol}}, \
                 {{symbols}}, {{symbol|re}} and {{symbols|re}}",
                p.escape_debug()
            ),
            Self::Literal(rule) => write!(
                f,
                "has literal text that makes every value invalid: it {}",
                rule.says()
            ),
        }
    }
}

/// Why a string is not a [`BindTemplate`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("bind template `{}` {rule}", template.escape_debug())]
pub struct InvalidBindTemplate {
    pub template: String,
    pub rule: TemplateRule,
}

/// What a template is rendered from: one file, and one match in it or all of
/// them.
#[derive(Debug, Clone, Copy)]
pub struct BindInput<'a> {
    /// The file's on-disk path relative to the declaring package.
    pub file: &'a str,
    /// This match's capture, for a symbol row.
    pub symbol: Option<&'a str>,
    /// Every capture in the file, in file order, deduplicated.
    pub symbols: &'a [&'a str],
}

impl BindTemplate {
    pub fn new(source: &str) -> Result<Self, InvalidBindTemplate> {
        let err = |rule| InvalidBindTemplate {
            template: source.to_owned(),
            rule,
        };
        let parts = parse(source).map_err(err)?;
        if parts.is_empty() {
            return Err(err(TemplateRule::Empty));
        }
        for (i, part) in parts.iter().enumerate() {
            if let Part::Literal(lit) = part
                && let Err(rule) = ParamValue::check(lit)
            {
                // A literal holding `"`, a control or format character, or
                // `${` makes every value invalid; so does a leading `-`, but
                // only at the start. A placeholder can never supply the `{` of
                // a `${` (`{{` is a literal), so literals alone decide it.
                let fatal = match rule {
                    ParamValueRule::LeadingDash => i == 0,
                    ParamValueRule::Empty => false,
                    ParamValueRule::TooLong
                    | ParamValueRule::Quote
                    | ParamValueRule::ControlOrFormat
                    | ParamValueRule::TemplateOpen => true,
                };
                if fatal {
                    return Err(err(TemplateRule::Literal(rule)));
                }
            }
        }
        Ok(Self {
            source: source.into(),
            parts: parts.into(),
        })
    }

    pub fn source(&self) -> &Arc<str> {
        &self.source
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Whether it reads `{symbol}` (one row per match).
    pub fn uses_symbol(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Symbol { .. }))
    }

    /// Whether it reads `{symbols}` (one row per file).
    pub fn uses_symbols(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Symbols { .. }))
    }

    /// The value for `input`. A result that is not a [`ParamValue`] (an
    /// empty capture, a `"` in it) is never produced: the resolver reports it
    /// as `value_unaddressable`.
    pub fn render(&self, input: BindInput<'_>) -> Result<ParamValue, InvalidParamValue> {
        let mut out = String::new();
        for part in self.parts.iter() {
            match part {
                Part::Literal(l) => out.push_str(l),
                Part::File => out.push_str(input.file),
                Part::Symbol { re } => push_capture(&mut out, input.symbol.unwrap_or(""), *re),
                Part::Symbols { re } => {
                    for (i, s) in input.symbols.iter().enumerate() {
                        if i > 0 {
                            out.push('|');
                        }
                        push_capture(&mut out, s, *re);
                    }
                }
            }
        }
        ParamValue::new(&out)
    }
}

fn push_capture(out: &mut String, capture: &str, re: bool) {
    if re {
        regex_syntax::escape_into(capture, out);
    } else {
        out.push_str(capture);
    }
}

fn parse(source: &str) -> Result<Vec<Part>, TemplateRule> {
    let mut parts = Vec::new();
    let mut lit = String::new();
    let mut chars = source.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '{' if chars.peek().map(|&(_, n)| n) == Some('{') => {
                chars.next();
                lit.push('{');
            }
            '}' if chars.peek().map(|&(_, n)| n) == Some('}') => {
                chars.next();
                lit.push('}');
            }
            '}' => return Err(TemplateRule::StrayBrace),
            '{' => {
                let start = i + 1;
                let end = loop {
                    match chars.next() {
                        Some((j, '}')) => break j,
                        Some((_, '{')) | None => return Err(TemplateRule::Unclosed),
                        Some(_) => {}
                    }
                };
                let name = source.get(start..end).unwrap_or_default();
                let part = match name {
                    "file" => Part::File,
                    "symbol" => Part::Symbol { re: false },
                    "symbol|re" => Part::Symbol { re: true },
                    "symbols" => Part::Symbols { re: false },
                    "symbols|re" => Part::Symbols { re: true },
                    other => return Err(TemplateRule::UnknownPlaceholder(other.to_owned())),
                };
                if !lit.is_empty() {
                    parts.push(Part::Literal(std::mem::take(&mut lit).into()));
                }
                parts.push(part);
            }
            c => lit.push(c),
        }
    }
    if !lit.is_empty() {
        parts.push(Part::Literal(lit.into()));
    }
    Ok(parts)
}

impl fmt::Debug for BindTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.source, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(t: &str, input: BindInput<'_>) -> String {
        BindTemplate::new(t)
            .expect(t)
            .render(input)
            .expect("a value")
            .as_str()
            .to_owned()
    }

    /// `bind_templates`, the parse/validation half plus rendering.
    #[test]
    fn bind_templates() {
        let input = BindInput {
            file: "cart.test.ts",
            symbol: Some("rejects (expired) codes"),
            symbols: &["TestA", "Test.B"],
        };
        assert_eq!(render("{file}", input), "cart.test.ts");
        assert_eq!(render("{symbol}", input), "rejects (expired) codes");
        assert_eq!(render("{symbol|re}$", input), r"rejects \(expired\) codes$");
        assert_eq!(render("{symbols}", input), "TestA|Test.B");
        assert_eq!(render("{symbols|re}", input), r"TestA|Test\.B");
        assert_eq!(
            render("{file}::{symbol}", input),
            "cart.test.ts::rejects (expired) codes"
        );
        assert_eq!(render("{{{file}}}", input), "{cart.test.ts}");
        assert_eq!(
            render("^(?:{symbol})$", input),
            "^(?:rejects (expired) codes)$"
        );

        for (t, rule) in [
            ("", TemplateRule::Empty),
            ("{line}", TemplateRule::UnknownPlaceholder("line".into())),
            ("{File}", TemplateRule::UnknownPlaceholder("File".into())),
            (
                "{symbol|x}",
                TemplateRule::UnknownPlaceholder("symbol|x".into()),
            ),
            ("{}", TemplateRule::UnknownPlaceholder(String::new())),
            ("{file", TemplateRule::Unclosed),
            ("{fi{le}", TemplateRule::Unclosed),
            ("file}", TemplateRule::StrayBrace),
            ("\"{file}\"", TemplateRule::Literal(ParamValueRule::Quote)),
            (
                "${{{file}}}",
                TemplateRule::Literal(ParamValueRule::TemplateOpen),
            ),
            (
                "-k {symbol}",
                TemplateRule::Literal(ParamValueRule::LeadingDash),
            ),
            (
                "a\u{202E}{file}",
                TemplateRule::Literal(ParamValueRule::ControlOrFormat),
            ),
        ] {
            assert_eq!(BindTemplate::new(t).map_err(|e| e.rule), Err(rule), "{t:?}");
        }
        // A `-` later in the template is fine, and `$` before a placeholder is
        // not `${`.
        assert_eq!(render("{file}-x", input), "cart.test.ts-x");
        assert_eq!(render("${file}", input), "$cart.test.ts");

        // An empty result is never produced.
        let empty = BindInput {
            file: "f",
            symbol: Some(""),
            symbols: &[],
        };
        let t = BindTemplate::new("{symbol}").expect("ok");
        assert_eq!(
            t.render(empty).map_err(|e| e.rule),
            Err(ParamValueRule::Empty)
        );
        // Nor one a capture makes invalid.
        let quoted = BindInput {
            file: "f",
            symbol: Some("says \"hi\""),
            symbols: &[],
        };
        assert_eq!(
            t.render(quoted).map_err(|e| e.rule),
            Err(ParamValueRule::Quote)
        );
    }
}
