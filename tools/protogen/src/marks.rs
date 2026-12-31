//! `protocol/marks.txt`: what each message and field is for. One mark a line, sorted by bytes; lines
//! that start with `#`, all before the first mark, are comments. The format is not frozen and
//! nothing in the file is in a digest.
//!
//! ```text
//! display_only <Msg>              nothing in it reaches a cache key, an output or a decision
//! identity <Msg>                  carries a target's identity; every field of it, and of what it
//!                                 holds, is `keyed` or `not_keyed`
//! keyed <Msg>.<field>
//! no_key <Msg> <reason>           not `display_only`, yet heph folds nothing of it into a key; the
//!                                 reason says where a fact in it still counts
//! not_keyed <Msg>.<field>
//! run_sees <Msg>.<field> <reason> beside `not_keyed`, or in a `no_key` message: it changes what a
//!                                 run sees, and this puts it in the key, or says why nothing does
//! run_unseen <Msg>.<field> <reason>
//!                                 in the same places: no run can tell whether it was there. Only
//!                                 needed where a feature leaves the field out
//! ```
//!
//! What crosses between `driver.parse` and the end of a run can reach the outputs, whether or not a
//! key covers it. A side that leaves such a field out for an older peer makes the run differ, and the
//! result is stored under the key that a newer peer computes. So a field that is not `display_only`
//! is left out only with a `run_sees` or `run_unseen` mark, whichever side sends it.

use anyhow::{Context, bail};
use std::collections::{BTreeMap, BTreeSet};

/// The file, by mark.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    pub identity: BTreeSet<String>,
    pub display_only: BTreeSet<String>,
    /// With the reason.
    pub no_key: BTreeMap<String, String>,
    pub keyed: BTreeSet<String>,
    pub not_keyed: BTreeSet<String>,
    /// With the reason.
    pub run_sees: BTreeMap<String, String>,
    /// With the reason.
    pub run_unseen: BTreeMap<String, String>,
}

impl Marks {
    /// Reads the file. `check::marks` checks that what it names exists.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut marks = Self::default();
        let mut before = "";
        for (i, line) in text.lines().enumerate() {
            if line.starts_with('#') && before.is_empty() {
                continue;
            }
            marks
                .line(line)
                .with_context(|| format!("line {}: `{line}`", i + 1))?;
            if line <= before {
                bail!(
                    "line {}: `{line}` stands twice, or not in the order of its bytes",
                    i + 1
                );
            }
            before = line;
        }
        Ok(marks)
    }

    fn line(&mut self, line: &str) -> anyhow::Result<()> {
        let (mark, rest) = line
            .split_once(' ')
            .context("a mark, a space, and what it is on")?;
        let (on, reason) = match rest.split_once(' ') {
            Some((on, reason)) => (on, reason.trim()),
            None => (rest, ""),
        };
        let with_reason = match mark {
            "no_key" => Some(&mut self.no_key),
            "run_sees" => Some(&mut self.run_sees),
            "run_unseen" => Some(&mut self.run_unseen),
            _ => None,
        };
        if let Some(marks) = with_reason {
            if reason.is_empty() {
                bail!("needs its reason");
            }
            marks.insert(on.to_owned(), reason.to_owned());
            return Ok(());
        }
        let marks = match mark {
            "identity" => &mut self.identity,
            "display_only" => &mut self.display_only,
            "keyed" => &mut self.keyed,
            "not_keyed" => &mut self.not_keyed,
            _ => bail!("no mark is called `{mark}`"),
        };
        if !reason.is_empty() {
            bail!("takes no reason");
        }
        marks.insert(on.to_owned());
        Ok(())
    }
}
