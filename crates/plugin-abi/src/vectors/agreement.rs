//! `agree.vectors`: pairs of hellos, and what two sides make of them (frozen).
//!
//! ```text
//! heph-vectors 1
//!
//! feature 1 plugin driver
//! feature 1 heph assets
//!
//! host 0801…
//! plugin 0801…
//! ok 3 f2f1ba4eaa674d22643563c519a1033c
//!
//! host -
//! plugin 0801…
//! refuse 1
//! ```
//!
//! The first block is the table of features both sides are built with. A side
//! whose build ends at a lower number has only the lines up to that number,
//! and reaches the same answer. The features are invented for this file. The
//! real features of number 1 are in the schema. A line holds only what decides
//! an answer. It leaves out the fallback of a feature and what a relay does
//! with the feature.

use super::{Block, Error, HEADER, Problem, blocks, checked, from_hex, line, number, to_hex};
use crate::agree::{Side, is_feature_name};
use std::collections::BTreeSet;

/// What `agree.vectors` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreement {
    pub features: Vec<Feature>,
    pub records: Vec<Record>,
}

/// One feature of the table: what [`agree`](crate::agree::agree) reads of a
/// [`crate::agree::Feature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    pub added: u32,
    pub side: Side,
    pub name: String,
}

/// Two encoded hellos and the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub host: Vec<u8>,
    pub plugin: Vec<u8>,
    pub answer: Answer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The number picked, and what `create` carries.
    Ok { number: u32, agreed: [u8; 16] },
    /// The rule that refused: 1, 2 or 4. Rule 3 only turns features off.
    Refuse { rule: u8 },
}

impl Agreement {
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let mut blocks = blocks(bytes)?.into_iter();
        let mut features = Vec::new();
        let mut seen = BTreeSet::new();
        let mut end = 0;
        if let Some(mut table) = blocks.next() {
            // The table has at least one line, as every block does.
            while features.is_empty() || !table.lines.is_empty() {
                let line = table.next;
                let feature = feature(&mut table)?;
                if !seen.insert(feature.name.clone()) {
                    let name = feature.name;
                    let problem = Problem::DoubleName { name };
                    return Err(Error { line, problem });
                }
                features.push(feature);
            }
            end = table.next;
        }
        let records = blocks.map(record).collect::<Result<Vec<_>, _>>()?;
        if records.is_empty() {
            let problem = Problem::NoRecords;
            return Err(Error { line: end, problem });
        }
        Ok(Agreement { features, records })
    }

    /// The only text for this value. Fails on a value that no file can hold.
    pub fn write(&self) -> Result<String, Error> {
        let mut text = format!("{HEADER}\n\n");
        for feature in &self.features {
            let words = [
                "feature",
                &feature.added.to_string(),
                feature.side.word(),
                &feature.name,
            ];
            line(&mut text, &words);
        }
        for record in &self.records {
            text.push('\n');
            line(&mut text, &["host", &to_hex(&record.host)]);
            line(&mut text, &["plugin", &to_hex(&record.plugin)]);
            match record.answer {
                Answer::Ok { number, agreed } => {
                    let words = ["ok", &number.to_string(), &hex::encode(agreed)];
                    line(&mut text, &words);
                }
                Answer::Refuse { rule } => line(&mut text, &["refuse", &rule.to_string()]),
            }
        }
        checked(text, |bytes| Ok(Agreement::read(bytes)? == *self))
    }
}

fn feature(table: &mut Block<'_>) -> Result<Feature, Error> {
    const FEATURE: &str = "`feature`, a number, `heph` or `plugin`, and a name";
    table.take(FEATURE, |words| match *words {
        ["feature", added, side, name] => Some(Feature {
            added: number(added)?,
            side: [Side::Heph, Side::Plugin]
                .into_iter()
                .find(|s| s.word() == side)?,
            name: Some(name).filter(|n| is_feature_name(n))?.to_owned(),
        }),
        _ => None,
    })
}

fn record(mut block: Block<'_>) -> Result<Record, Error> {
    const ANSWER: &str =
        "`ok`, a number and 16 bytes in hex, or `refuse 1`, `refuse 2` or `refuse 4`";
    let host = block.message("host", "`host` and a hello in hex")?;
    let plugin = block.message("plugin", "`plugin` and a hello in hex")?;
    let answer = block.take(ANSWER, |words| match *words {
        ["ok", picked, agreed] => Some(Answer::Ok {
            number: number(picked)?,
            agreed: from_hex(agreed)?.try_into().ok()?,
        }),
        ["refuse", "1"] => Some(Answer::Refuse { rule: 1 }),
        ["refuse", "2"] => Some(Answer::Refuse { rule: 2 }),
        ["refuse", "4"] => Some(Answer::Refuse { rule: 4 }),
        _ => None,
    })?;
    block.finish()?;
    Ok(Record {
        host,
        plugin,
        answer,
    })
}
