//! What no comment may hold.

use crate::lex::{Kind, Lang, lex};
use anyhow::Context;
use regex::Regex;

/// Names that have the form of a spec ID.
const NAMES: &[&str] = &["S3", "R2", "K8s"];

/// Standards and licenses, whose numbers have the form of a spec ID: `UTF-8`.
const STANDARDS: &[&str] = &["UTF-", "SHA-", "ISO-", "GPL-", "MPL-"];

/// A spec ID: `I4`, `D6.1c`, `R-I5`, `RUN-19`.
const ID: &str = r"(?:[A-Z]{1,5}-)?[A-Z]\d{1,3}(?:[a-z]|\.\d+[a-z]?|-\d+)?|[A-Z]{2,5}-\d{1,3}";

const SPEC_ID: &str = "a spec ID";
const PR_NUMBER: &str = "a bare PR number: link it or drop it";
const DESIGN: &str = "a reference to a design doc or a PR";

/// A rule of the gosec linter, which is a real name: `G101`.
fn is_gosec_rule(text: &str) -> bool {
    text.len() == 4 && text.starts_with('G')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub what: String,
}

#[derive(Debug)]
pub struct Rules {
    /// What is not prose: code between backticks, a quoted value, a URL.
    not_prose: Regex,
    id: Regex,
    pr: Regex,
    date: Regex,
    design: Regex,
    /// How a message in a string cites a spec ID: in brackets, or before a colon at the start.
    cited: Regex,
}

impl Rules {
    pub fn new() -> anyhow::Result<Self> {
        let regex = |re: &str| Regex::new(re).with_context(|| format!("compiling {re}"));
        Ok(Self {
            not_prose: regex(r#"`[^`]*`|"[^" ]*"|\b[a-z]+://\S+"#)?,
            id: regex(&format!(r"(?:^|[\s(\[,;:/*])({ID})(?:$|[\s)\],;:.*/])"))?,
            pr: regex(r"(?:^|[\s(\[,;:/])(#\d{2,5}|PRs? #?\d+)\b")?,
            date: regex(r"\b(20\d\d-\d\d-\d\d)(?:$|[^\dT])")?,
            design: regex(
                r"(?i)(\bdesign doc\b|\bSPEC\.md\b|\(spec\b[^)]|\bconfirmed by the user\b|\bthis PR\b|\b(?:decision|invariant|finding) \d+)",
            )?,
            cited: regex(&format!(r#"(?:\(|^")((?:{ID})(?:, (?:{ID}))*)(?:\)|: )"#))?,
        })
    }

    pub fn check(&self, text: &str, lang: Lang) -> Vec<Finding> {
        let mut found = Vec::new();
        for token in lex(text, lang) {
            match token.kind {
                Kind::Comment => {
                    for (at, line) in token.text.lines().enumerate() {
                        self.comment(token.line + at, line, &mut found);
                    }
                }
                Kind::Str => {
                    for cited in self.cited.captures_iter(&token.text) {
                        push(&mut found, token.line, "a spec ID in a message", &cited);
                    }
                }
                Kind::Word | Kind::Punct => {}
            }
        }
        found
    }

    /// Checks the prose of a doc. It may have dates, because a record of measurements keeps its
    /// own, and an ID that starts a line of the same doc, because that line defines it.
    pub fn check_doc(&self, prose: &[(usize, &str)]) -> Vec<Finding> {
        let mut found = Vec::new();
        for (at, line) in prose {
            let line = self.not_prose.replace_all(line, " ~ ");
            for captures in self.id.captures_iter(&line) {
                let id = captures.get(1).map_or("", |m| m.as_str());
                let defined = prose.iter().any(|(_, line)| {
                    line.trim_start_matches(['|', '-', '*', '#', ' '])
                        .strip_prefix(id)
                        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
                });
                if !defined {
                    push(&mut found, *at, SPEC_ID, &captures);
                }
            }
            for (what, re) in [(PR_NUMBER, &self.pr), (DESIGN, &self.design)] {
                for captures in re.captures_iter(&line) {
                    push(&mut found, *at, what, &captures);
                }
            }
        }
        found
    }

    fn comment(&self, at: usize, line: &str, found: &mut Vec<Finding>) {
        // A blank stays, so that what stood on both sides is not joined.
        let prose = self.not_prose.replace_all(line, " ~ ");
        for (what, re) in [
            (SPEC_ID, &self.id),
            (PR_NUMBER, &self.pr),
            ("a date", &self.date),
            (DESIGN, &self.design),
        ] {
            for captures in re.captures_iter(&prose) {
                push(found, at, what, &captures);
            }
        }
    }
}

fn push(found: &mut Vec<Finding>, line: usize, what: &str, captures: &regex::Captures<'_>) {
    let text = captures.get(1).map_or("", |m| m.as_str());
    let real_name = NAMES.contains(&text)
        || is_gosec_rule(text)
        || STANDARDS.iter().any(|s| text.starts_with(s));
    if !real_name {
        found.push(Finding {
            line,
            what: format!("{what}: {text}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<String> {
        let rules = Rules::new().expect("rules");
        rules
            .check(text, Lang::Rust)
            .into_iter()
            .map(|f| f.what)
            .collect()
    }

    #[test]
    fn what_a_reader_cannot_look_up_is_found() {
        for text in [
            "// Never exported (I10).",
            "/// D12: one target.",
            "/// One target (D12, R-I5).",
            "// R6-7: typed.",
            "// It kept none (RUN-19).",
            "assert!(a, \"PV-5: names the path\");",
            "// **STAGE-1 (PR 9): it fails.",
            "/// The most named (D6.1c).",
            "// The failure #180 fixed.",
            "// Broken until #218.",
            "// Accepted (user, 2026-10-06).",
            "//! One file (spec \"The resolver\").",
            "// See the design doc.",
            "// One write at a time (Decision 19).",
            "/* a\n * b (I3)\n */",
            "/// `code` then D7.",
        ] {
            assert!(!found(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn what_only_looks_like_one_is_not() {
        for text in [
            "// S3 and R2 are stores.",
            "// Written as `D7` in the file.",
            "// The date `2025-01-01` is the oldest.",
            "// At 2025-01-01T00:00:00Z.",
            "// See https://github.com/hephbuild/heph/pull/225#issuecomment-1.",
            "// RFC 6749, SHA256, SHA-256, E2BIG, UTF-8, x86, K8s, HTTP2.",
            "// The `#[doc]` of issue#12 and a colour #1.",
            "// The \"I1\" value.",
            "// The spec of the target (specs too).",
            "let a = \"D7\"; let b = \"#180\"; let c = \"G101: a password\";",
            "struct D7;",
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn a_message_that_cites_an_id_is_found() {
        assert_eq!(
            found("assert!(ok, \"not remembered (D30, I2)\");"),
            ["a spec ID in a message: D30, I2"]
        );
    }

    #[test]
    fn a_doc_may_have_a_date_and_an_id_that_it_defines() {
        let rules = Rules::new().expect("rules");
        let doc = |lines: &[&'static str]| -> Vec<String> {
            let prose: Vec<_> = lines.iter().map(|line| (1, *line)).collect();
            let found = rules.check_doc(&prose);
            found.into_iter().map(|f| f.what).collect()
        };
        for lines in [
            &["Measured on 2026-11-25."][..],
            &["- **I7**: a lock.", "This holds (I7)."],
            &["| K2 | a key |", "See K2."],
        ] {
            assert_eq!(doc(lines), Vec::<String>::new(), "{lines:?}");
        }
        assert_eq!(doc(&["- I70: a lock.", "So (I7)."]), ["a spec ID: I7"]);
        assert_eq!(doc(&["Fixed in #180."]).len(), 1);
    }

    #[test]
    fn a_finding_has_the_line_it_is_on() {
        let rules = Rules::new().expect("rules");
        let found = rules.check("fn a() {}\n/*\n (I3)\n*/\n", Lang::Rust);
        assert_eq!(found.iter().map(|f| f.line).collect::<Vec<_>>(), [3]);
    }
}
