//! What the docs may not hold, and what a rewrite of a doc may not change.

use crate::same::Change;
use anyhow::Context;
use regex::Regex;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug)]
pub struct Markdown {
    link: Regex,
    code: Regex,
    /// What GitHub leaves out of a heading's anchor.
    not_in_anchor: Regex,
}

/// The lines of a doc, each with its number from 1, apart by what they are.
#[derive(Debug, Default)]
struct Parts<'a> {
    headings: Vec<(usize, &'a str)>,
    /// The fences too, because they name the language.
    blocks: Vec<(usize, &'a str)>,
    prose: Vec<(usize, &'a str)>,
}

fn parts(text: &str) -> Parts<'_> {
    let mut parts = Parts::default();
    let mut fence: Option<&str> = None;
    for (at, line) in text.lines().enumerate() {
        let at = at + 1;
        let start = line.trim_start();
        // A fence ends at one that is at least as long, with nothing after it.
        let ticks = start.len() - start.trim_start_matches('`').len();
        let marks = start.get(..ticks).unwrap_or_default();
        if let Some(open) = fence {
            parts.blocks.push((at, start));
            if ticks >= open.len() && start.trim_end().len() == ticks {
                fence = None;
            }
        } else if ticks >= 3 {
            fence = Some(marks);
            parts.blocks.push((at, start));
        } else if start.starts_with('#') && start.trim_start_matches('#').starts_with(' ') {
            parts.headings.push((at, line.trim_end()));
        } else {
            parts.prose.push((at, line));
        }
    }
    parts
}

impl Markdown {
    pub fn new() -> anyhow::Result<Self> {
        let regex = |re: &str| Regex::new(re).with_context(|| format!("compiling {re}"));
        Ok(Self {
            link: regex(r"\]\(([^)\s]+)(?:\s[^)]*)?\)")?,
            code: regex(r"`+[^`]+`+")?,
            not_in_anchor: regex(r"[^\p{L}\p{N}\p{M}_ -]")?,
        })
    }

    /// The prose and the headings, each with its line. Code blocks are not in it.
    pub fn prose<'a>(&self, text: &'a str) -> Vec<(usize, &'a str)> {
        let parts = parts(text);
        let mut lines = parts.prose;
        lines.extend(parts.headings);
        lines.sort_unstable_by_key(|(at, _)| *at);
        lines
    }

    /// The links to other places of the repository, each with its line.
    pub fn links(&self, text: &str) -> Vec<(usize, String)> {
        let mut links = Vec::new();
        for (at, line) in self.prose(text) {
            let line = self.code.replace_all(line, "~");
            for captures in self.link.captures_iter(&line) {
                let to = captures.get(1).map_or("", |m| m.as_str());
                if !to.contains("://") && !to.starts_with("mailto:") {
                    links.push((at, to.to_owned()));
                }
            }
        }
        links
    }

    /// The anchors that GitHub gives the headings of `text`.
    pub fn anchors(&self, text: &str) -> HashSet<String> {
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut anchors = HashSet::new();
        for (_, heading) in parts(text).headings {
            let title = heading.trim_start().trim_start_matches('#').trim();
            let title = self.link_text(title).to_lowercase();
            let anchor = self.not_in_anchor.replace_all(&title, "").replace(' ', "-");
            let times = seen.entry(anchor.clone()).or_default();
            anchors.insert(match *times {
                0 => anchor,
                n => format!("{anchor}-{n}"),
            });
            *times += 1;
        }
        anchors
    }

    /// `title` with the text of each link in place of the link.
    fn link_text(&self, title: &str) -> String {
        self.link.replace_all(title, "]").into_owned()
    }

    /// The headings that differ and the inline code that is gone, or the first difference in a
    /// code block.
    pub fn compare(&self, old: &str, new: &str) -> Result<Vec<Change>, Change> {
        let (a, b) = (parts(old), parts(new));
        if let Some(change) = differences(&a.blocks, &b.blocks).into_iter().next() {
            return Err(change);
        }
        let mut changes = differences(&a.headings, &b.headings);
        let kept: HashSet<&str> = self.spans(new).collect();
        let mut gone: Vec<&str> = self.spans(old).filter(|s| !kept.contains(s)).collect();
        gone.sort_unstable();
        gone.dedup();
        changes.extend(gone.into_iter().map(|span| Change {
            line: 0,
            old: span.to_owned(),
            new: "nothing".to_owned(),
        }));
        Ok(changes)
    }

    fn spans<'a>(&'a self, text: &'a str) -> impl Iterator<Item = &'a str> {
        self.prose(text)
            .into_iter()
            .flat_map(|(_, line)| self.code.find_iter(line).map(|m| m.as_str()))
    }
}

fn differences(old: &[(usize, &str)], new: &[(usize, &str)]) -> Vec<Change> {
    let line = |at: usize| new.get(at).or(new.last()).map_or(1, |(line, _)| *line);
    let text = |of: Option<&(usize, &str)>| of.map_or("nothing", |(_, text)| *text).to_owned();
    (0..old.len().max(new.len()))
        .filter(|at| old.get(*at).map(|l| l.1) != new.get(*at).map(|l| l.1))
        .map(|at| Change {
            line: line(at),
            old: text(old.get(at)),
            new: text(new.get(at)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markdown() -> Markdown {
        Markdown::new().expect("markdown")
    }

    #[test]
    fn anchors_are_those_of_github() {
        let text = "# A `heph run` of //x:y\n## Why?\n## Why?\n```sh\n# no heading\n```\n\
                    ## [A link](x.md) — and_more\n";
        let anchors = markdown().anchors(text);
        for anchor in ["a-heph-run-of-xy", "why", "why-1", "a-link--and_more"] {
            assert!(anchors.contains(anchor), "{anchor}: {anchors:?}");
        }
        assert_eq!(anchors.len(), 4, "{anchors:?}");
    }

    #[test]
    fn only_links_into_the_repository_are_given() {
        let text =
            "See [a](A.md#x \"t\") and [b](https://b.c).\n`[c](C.md)`\n```\n[d](D.md)\n```\n";
        assert_eq!(markdown().links(text), [(1, "A.md#x".to_owned())]);
    }

    #[test]
    fn a_fence_ends_at_one_as_long() {
        let text = "````md\n```\nD7\n```\n````\nafter\n";
        assert_eq!(markdown().prose(text), [(6, "after")]);
    }

    #[test]
    fn a_changed_code_block_is_an_error() {
        let old = "Text.\n```sh\nheph run //a\n```\n";
        let new = "Other text.\n```sh\nheph run //b\n```\n";
        let change = markdown().compare(old, new).expect_err("the block differs");
        assert_eq!((change.line, change.new.as_str()), (3, "heph run //b"));
    }

    #[test]
    fn a_changed_heading_and_lost_code_are_reported() {
        let old = "# One\nSet `a` and `b`.\n";
        let new = "# Two\n\nSet `b`.\n";
        let changes = markdown().compare(old, new).expect("no block differs");
        let old: Vec<&str> = changes.iter().map(|c| c.old.as_str()).collect();
        assert_eq!(old, ["# One", "`a`"]);
    }
}
