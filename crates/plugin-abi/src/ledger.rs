//! The ledger of the plugin protocol's numbers (`protocol/ledger.txt`) and what is recorded beside it
//! (`protocol/exceptions.txt`). Both formats are frozen, and both are read whole or not at all.
//!
//! `tools/protogen` compiles this file too, so the file uses nothing of this crate. The tool
//! generates code for this crate, so it cannot depend on it.

use anyhow::{Context, bail, ensure};

/// One protocol number, as published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub number: u32,
    /// The value a hello carries. Never recomputed.
    pub digest: [u8; 8],
    pub title: String,
}

/// Every number, from 1, rising by one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ledger(pub Vec<Entry>);

/// A line of `protocol/exceptions.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exception {
    /// The number's published digest is not the one that its definition gives. `digest` is the one
    /// that it gives.
    Recomputed {
        number: u32,
        digest: [u8; 8],
        reason: String,
    },
    /// The user decided that this number breaks something older.
    Break { number: u32, what: String },
}

/// The lines of a file in which every line ends in LF and none is empty, has a CR or a tab, or has
/// white space at either end.
fn lines(text: &str) -> anyhow::Result<Vec<&str>> {
    let Some(body) = text.strip_suffix('\n') else {
        ensure!(text.is_empty(), "the last line does not end in a line feed");
        return Ok(Vec::new());
    };
    let lines: Vec<&str> = body.split('\n').collect();
    for (i, line) in lines.iter().enumerate() {
        ensure!(!line.is_empty(), "line {} is empty", i + 1);
        ensure!(
            line.trim() == *line,
            "line {} starts or ends with white space",
            i + 1
        );
        ensure!(
            !line.contains(['\r', '\t']),
            "line {} has a tab or a carriage return",
            i + 1
        );
    }
    Ok(lines)
}

/// A number from 1, in decimal without a leading zero.
fn number(text: &str) -> anyhow::Result<u32> {
    ensure!(
        !text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit()),
        "`{text}` is no number from 1 without a leading zero"
    );
    text.parse()
        .with_context(|| format!("reading the number `{text}`"))
}

/// 16 lower-case hex digits.
fn digest(text: &str) -> anyhow::Result<[u8; 8]> {
    ensure!(
        text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "`{text}` is no digest: 16 lower-case hex digits"
    );
    let value =
        u64::from_str_radix(text, 16).with_context(|| format!("reading the digest `{text}`"))?;
    Ok(value.to_be_bytes())
}

/// The first word, and the rest behind one space.
fn word(text: &str) -> anyhow::Result<(&str, &str)> {
    let (word, rest) = text
        .split_once(' ')
        .context("something is missing at the end")?;
    ensure!(!rest.starts_with(' '), "words stand behind single spaces");
    Ok((word, rest))
}

impl Ledger {
    /// Reads `<number> <16 hex digits> <title>` lines.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut out: Vec<Entry> = Vec::new();
        for (i, line) in lines(text)?.into_iter().enumerate() {
            let entry = Self::entry(line).with_context(|| format!("line {}: `{line}`", i + 1))?;
            let wanted = out.last().map_or(1, |last| last.number.saturating_add(1));
            if entry.number != wanted {
                bail!(
                    "line {}: is number {}, but {wanted} is next",
                    i + 1,
                    entry.number
                );
            }
            out.push(entry);
        }
        Ok(Self(out))
    }

    fn entry(line: &str) -> anyhow::Result<Entry> {
        let (n, rest) = word(line)?;
        let (hex, title) = word(rest)?;
        Ok(Entry {
            number: number(n)?,
            digest: digest(hex)?,
            title: title.to_owned(),
        })
    }

    /// The highest number, 0 when there is none.
    pub fn newest(&self) -> u32 {
        self.0.last().map_or(0, |entry| entry.number)
    }

    /// The digests of `min` to `max` in order, as a hello carries them. `None` when the ledger
    /// does not have every one of them.
    pub fn digests(&self, min: u32, max: u32) -> Option<Vec<u8>> {
        let from = usize::try_from(min.checked_sub(1)?).ok()?;
        let to = usize::try_from(max).ok()?;
        let entries = self.0.get(from..to)?;
        Some(entries.iter().flat_map(|entry| entry.digest).collect())
    }
}

impl Exception {
    /// Reads `<number> recomputed=<16 hex digits> <reason>` and `<number> break <what>` lines, for
    /// numbers that are in `ledger`. A number has each kind at most once.
    pub fn parse_all(text: &str, ledger: &Ledger) -> anyhow::Result<Vec<Self>> {
        let mut out: Vec<Self> = Vec::new();
        for (i, line) in lines(text)?.into_iter().enumerate() {
            let exception =
                Self::parse(line).with_context(|| format!("line {}: `{line}`", i + 1))?;
            let n = exception.number();
            if n > ledger.newest() {
                bail!(
                    "line {}: is about number {n}, which the ledger does not have",
                    i + 1
                );
            }
            let kind = std::mem::discriminant(&exception);
            if out
                .iter()
                .any(|e| e.number() == n && std::mem::discriminant(e) == kind)
            {
                bail!("line {}: is the second of its kind about number {n}", i + 1);
            }
            out.push(exception);
        }
        Ok(out)
    }

    fn parse(line: &str) -> anyhow::Result<Self> {
        let (n, rest) = word(line)?;
        let number = number(n)?;
        let (kind, why) = word(rest)?;
        if let Some(hex) = kind.strip_prefix("recomputed=") {
            return Ok(Self::Recomputed {
                number,
                digest: digest(hex)?,
                reason: why.to_owned(),
            });
        }
        ensure!(
            kind == "break",
            "`{kind}` is neither `recomputed=<digest>` nor `break`"
        );
        Ok(Self::Break {
            number,
            what: why.to_owned(),
        })
    }

    pub fn number(&self) -> u32 {
        match self {
            Self::Recomputed { number, .. } | Self::Break { number, .. } => *number,
        }
    }
}
