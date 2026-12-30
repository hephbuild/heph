//! What was recorded at each protocol number. `recorded/<scenario>.json` is what a plugin and heph
//! say to each other at number 1. `recorded/<number>/<scenario>.json` is there only if they say
//! something else than at the number before, and has only the lines that differ. In each of its two
//! lists, a number `n` stands for the next `n` lines as they were, and `-n` for `n` lines that are not
//! said any more. A scenario that came later has its first recording, all of it, at the number that
//! was the newest then, and is not played below that.
//!
//! Plugins that people have built speak the older numbers, so what is recorded there stays:
//! [`UPDATE`] writes the newest number's folder and no other, and `scripts/protocol-frozen.sh` holds
//! what is merged. A new number needs nothing here: they are counted from the ledger.

use crate::link::newest;
use anyhow::{Context as _, bail, ensure};
use serde_json::{Map, Value as Json, json};
use similar::{Algorithm, DiffOp, capture_diff_slices};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Records what happens at the newest number instead of comparing with it.
pub const UPDATE: &str = "HEPH_FIXTURE_UPDATE";

const SIDES: [&str; 2] = ["got", "sent"];

pub struct Recordings {
    dir: PathBuf,
    pub newest: u32,
}

impl Recordings {
    /// Those of this checkout.
    pub fn here() -> anyhow::Result<Self> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance/recorded");
        Ok(Self {
            dir,
            newest: newest()?,
        })
    }

    fn file(&self, scenario: &str, number: u32) -> PathBuf {
        let dir = match number {
            1 => self.dir.clone(),
            later => self.dir.join(later.to_string()),
        };
        dir.join(format!("{scenario}.json"))
    }

    /// The numbers to play `scenario` at, the newest one first.
    pub fn numbers(&self, scenario: &str) -> Vec<u32> {
        let recorded = |n: &u32| self.file(scenario, *n).exists();
        let first = (1..=self.newest).find(recorded).unwrap_or(self.newest);
        (first..=self.newest).rev().collect()
    }

    /// The scenarios that have a recording at any number. Fails for a file that nothing reads.
    pub fn scenarios(&self) -> anyhow::Result<BTreeSet<String>> {
        let mut scenarios = BTreeSet::new();
        for number in 1..=self.newest {
            let file = self.file("a", number);
            let dir = file.parent().context("the recordings' directory")?;
            let files = match std::fs::read_dir(dir) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                files => files.with_context(|| format!("listing {}", dir.display()))?,
            };
            for file in files {
                let path = file.context("a recording")?.path();
                let name = path.file_stem().unwrap_or_default().to_string_lossy();
                if number == 1 && path.is_dir() {
                    let known = name.parse().is_ok_and(|n| (2..=self.newest).contains(&n));
                    ensure!(known, "{} is no number's folder", path.display());
                    continue;
                }
                ensure!(
                    path == self.file(&name, number),
                    "{} is no recording",
                    path.display()
                );
                scenarios.insert(name.into_owned());
            }
        }
        Ok(scenarios)
    }

    fn own(&self, scenario: &str, number: u32) -> anyhow::Result<Option<String>> {
        let file = self.file(scenario, number);
        match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            text => Ok(Some(
                text.with_context(|| format!("reading {}", file.display()))?,
            )),
        }
    }

    /// The whole recording of `scenario` at `number`, as [`text`] has it. `None` below its first one.
    pub fn at(&self, scenario: &str, number: u32) -> anyhow::Result<Option<String>> {
        let mut whole = self.own(scenario, 1)?;
        for number in 2..=number {
            if let Some(own) = self.own(scenario, number)? {
                let later = later(whole.as_deref(), &own);
                let file = self.file(scenario, number);
                whole = Some(later.with_context(|| format!("reading {}", file.display()))?);
            }
        }
        Ok(whole)
    }

    /// Holds what happened in `scenario` at `number` against its recording, or records it if this is
    /// to `update` and `number` is the newest.
    pub fn hold(&self, scenario: &str, number: u32, now: &str, update: bool) -> anyhow::Result<()> {
        let file = self.file(scenario, number);
        let before = match number {
            1 => None,
            _ => self.at(scenario, number.saturating_sub(1))?,
        };
        let same = before.as_deref() == Some(now);
        if update && number == self.newest {
            return match same {
                false => self.write(&file, &differences(before.as_deref(), now)?),
                true => match std::fs::remove_file(&file) {
                    Err(e) if e.kind() != ErrorKind::NotFound => {
                        Err(e).with_context(|| format!("removing {}", file.display()))
                    }
                    _ => Ok(()),
                },
            };
        }
        let means = if number == self.newest {
            format!("If that is meant, record it with {UPDATE}=1.")
        } else {
            format!(
                "Plugins that are built speak protocol {number}, so its recordings stay: heph has to do what it did."
            )
        };
        let recorded = self
            .at(scenario, number)?
            .with_context(|| format!("{} is not there. {means}", file.display()))?;
        let line = recorded.lines().zip(now.lines()).position(|(a, b)| a != b);
        let differs =
            line.and_then(|l| Some((l + 1, recorded.lines().nth(l)?, now.lines().nth(l)?)));
        ensure!(
            recorded == now,
            "What is recorded of {scenario} at protocol {number} is not what happens. First: {}. {means}\n\
             --- now ---\n{now}",
            differs.map_or_else(
                || "one ends before the other".to_owned(),
                |(at, recorded, now)| {
                    let (recorded, now) = where_they_differ(recorded, now);
                    format!("line {at}, `{recorded}`, is now `{now}`")
                }
            ),
        );
        ensure!(
            !(same && self.own(scenario, number)?.is_some()),
            "{} has nothing that differs from the number before. Remove it.",
            file.display()
        );
        Ok(())
    }

    /// Writes `file` at once: another test may read it, or write it too, since some scenarios are
    /// played a second time in a process of their own.
    fn write(&self, file: &Path, text: &str) -> anyhow::Result<()> {
        // The name beside it is this process's, so one writes at a time.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = file.parent().context("a recording's folder")?;
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
        // Not in the directory, of which every file is read.
        let mut new = self.dir.clone().into_os_string();
        new.push(format!(".{}", std::process::id()));
        std::fs::write(&new, text)
            .and_then(|()| std::fs::rename(&new, file))
            .with_context(|| format!("writing {}", file.display()))
    }
}

/// A recording, `{"got": …, "sent": …}`, as its file has it: one line for each thing that crossed, so
/// that a call that changes is one line of a diff.
pub fn text(recording: &Json) -> String {
    let lines = |of: &str| {
        let of = recording[of].as_array().into_iter().flatten();
        let of: Vec<_> = of.map(|line| format!("\n    {line}")).collect();
        let end = if of.is_empty() { "" } else { "\n  " };
        format!("[{}{end}]", of.join(","))
    };
    let (got, sent) = (lines("got"), lines("sent"));
    format!("{{\n  \"got\": {got},\n  \"sent\": {sent}\n}}\n")
}

fn sides(text: Option<&str>) -> anyhow::Result<[Vec<Json>; 2]> {
    let Some(text) = text else {
        return Ok([vec![], vec![]]);
    };
    let mut whole: Json = serde_json::from_str(text)?;
    let mut sides = [vec![], vec![]];
    for (side, name) in sides.iter_mut().zip(SIDES) {
        match whole.get_mut(name).map(Json::take) {
            Some(Json::Array(lines)) => *side = lines,
            _ => bail!("there is no {name:?}"),
        }
    }
    Ok(sides)
}

/// What the recording `before` is once `differences` are applied.
fn later(before: Option<&str>, differences: &str) -> anyhow::Result<String> {
    let (before, differences) = (sides(before)?, sides(Some(differences))?);
    let mut whole = Map::new();
    for ((name, before), differences) in SIDES.iter().zip(before).zip(differences) {
        let (mut lines, mut before) = (Vec::new(), before.into_iter());
        for line in differences {
            let Some(count) = line.as_i64() else {
                lines.push(line);
                continue;
            };
            let of = usize::try_from(count.unsigned_abs())?;
            let these: Vec<_> = before.by_ref().take(of).collect();
            ensure!(
                these.len() == of,
                "{name:?} has fewer lines at the number before"
            );
            if count > 0 {
                lines.extend(these);
            }
        }
        let left = before.count();
        ensure!(
            left == 0,
            "{name:?} says nothing of the last {left} lines of the number before"
        );
        whole.insert((*name).to_owned(), Json::Array(lines));
    }
    Ok(text(&Json::Object(whole)))
}

/// What turns the recording `before` into `now`, for [`later`].
fn differences(before: Option<&str>, now: &str) -> anyhow::Result<String> {
    let (before, now) = (sides(before)?, sides(Some(now))?);
    let mut all = Map::new();
    for ((name, before), now) in SIDES.iter().zip(before).zip(now) {
        let mut lines = Vec::new();
        for op in capture_diff_slices(Algorithm::Myers, &before, &now) {
            let gone = op.old_range().len();
            if matches!(op, DiffOp::Equal { .. }) {
                lines.push(json!(gone));
                continue;
            }
            if gone > 0 {
                lines.push(json!(-i64::try_from(gone)?));
            }
            lines.extend(now.get(op.new_range()).into_iter().flatten().cloned());
        }
        all.insert((*name).to_owned(), Json::Array(lines));
    }
    Ok(text(&Json::Object(all)))
}

/// The part of two lines around the first character that differs: a line may
/// have thousands.
fn where_they_differ(a: &str, b: &str) -> (String, String) {
    let same = a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count();
    let part = |line: &str| {
        line.chars()
            .skip(same.saturating_sub(80))
            .take(240)
            .collect()
    };
    (part(a), part(b))
}

/// A recording whose plugin was sent `sent`, and of which heph got one answer.
#[cfg(test)]
fn sent(sent: &[&str]) -> String {
    let sent: Vec<_> = sent.iter().map(|at| json!({"at": at})).collect();
    text(&json!({"got": [{"of": "a"}], "sent": sent}))
}

/// Recordings of their own, up to number 3, where `a` has one at number 1.
#[cfg(test)]
fn three() -> anyhow::Result<(hcore::fsutil::TempDir, Recordings)> {
    let dir = hcore::fsutil::tempdir()?;
    let all = Recordings {
        dir: dir.path().join("recorded"),
        newest: 3,
    };
    std::fs::create_dir(&all.dir)?;
    std::fs::write(all.file("a", 1), sent(&["x", "y", "z"]))?;
    Ok((dir, all))
}

#[cfg(test)]
fn refused(held: anyhow::Result<()>, says: &str) -> anyhow::Result<()> {
    let said = format!("{:#}", held.err().context("it passes")?);
    ensure!(said.contains(says), "{said}");
    Ok(())
}

/// Every file below `dir`, with what it has.
#[cfg(test)]
fn files(all: &Recordings) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let numbers = 1..=all.newest;
    let files = numbers.flat_map(|n| ["a", "b"].map(|scenario| all.file(scenario, n)));
    let there = files.filter(|file| file.exists());
    let read = there.map(|file| Ok((file.clone(), std::fs::read_to_string(&file)?)));
    read.collect()
}

/// Neither number 1's nor any other that is not the newest, also if it has a file of its own or none.
#[test]
fn an_update_writes_the_newest_number_only() -> anyhow::Result<()> {
    let (_dir, all) = three()?;
    let was = files(&all)?;
    for older in [1, 2] {
        let held = all.hold("a", older, &sent(&["x", "changed", "z"]), true);
        refused(held, &format!("speak protocol {older}"))?;
        ensure!(files(&all)? == was, "it wrote something of number {older}");
    }
    all.hold("a", 3, &sent(&["x", "changed", "z"]), true)?;
    let own = std::fs::read_to_string(all.file("a", 3))?;
    let only = text(&json!({"got": [1], "sent": [1, -1, {"at": "changed"}, 1]}));
    ensure!(own == only, "{own}");
    std::fs::remove_file(all.file("a", 3))?;
    ensure!(files(&all)? == was, "it wrote something else");
    Ok(())
}

/// Number 1 as long as it is the only one: its recording is the whole one, and no folder is made.
#[test]
fn an_update_of_the_only_number_writes_its_recording() -> anyhow::Result<()> {
    let (_dir, mut all) = three()?;
    all.newest = 1;
    let now = sent(&["x", "changed", "z"]);
    refused(all.hold("a", 1, &now, false), "record it with")?;
    all.hold("a", 1, &now, true)?;
    all.hold("a", 1, &now, false)?;
    ensure!(std::fs::read_to_string(all.file("a", 1))? == now);
    ensure!(std::fs::read_dir(&all.dir)?.count() == 1, "it wrote more");
    ensure!(all.numbers("a") == [1], "{:?}", all.numbers("a"));
    Ok(())
}

#[test]
fn a_number_has_only_what_differs_from_the_one_before() -> anyhow::Result<()> {
    let (_dir, mut all) = three()?;
    let (first, second) = (sent(&["x", "y", "z"]), sent(&["w", "x", "z", "v"]));
    all.newest = 2;
    all.hold("a", 2, &first, false)?;
    refused(all.hold("a", 2, &second, false), "is not what happens")?;
    all.hold("a", 2, &second, true)?;
    // The next number says nothing, and then what number 1 said.
    all.newest = 3;
    all.hold("a", 1, &first, false)?;
    all.hold("a", 2, &second, false)?;
    all.hold("a", 3, &second, false)?;
    all.hold("a", 3, &first, true)?;
    all.hold("a", 3, &first, false)?;
    ensure!(all.at("a", 2)? == Some(second), "number 2 has changed");
    ensure!(all.numbers("a") == [3, 2, 1], "{:?}", all.numbers("a"));
    Ok(())
}

#[test]
fn a_recording_without_a_difference_fails_and_an_update_removes_it() -> anyhow::Result<()> {
    let (_dir, all) = three()?;
    let was = sent(&["x", "y", "z"]);
    std::fs::create_dir(all.dir.join("3"))?;
    std::fs::write(all.file("a", 3), text(&json!({"got": [1], "sent": [2, 1]})))?;
    refused(all.hold("a", 3, &was, false), "nothing that differs")?;
    all.hold("a", 3, &was, true)?;
    ensure!(!all.file("a", 3).exists(), "it is still there");
    all.hold("a", 3, &was, false)
}

/// A scenario for what a number brought has no recording below it, and is not played there.
#[test]
fn a_later_scenario_begins_at_the_newest_number() -> anyhow::Result<()> {
    let (_dir, all) = three()?;
    let now = sent(&["new"]);
    ensure!(all.numbers("b") == [3], "{:?}", all.numbers("b"));
    refused(all.hold("b", 3, &now, false), "is not there")?;
    all.hold("b", 3, &now, true)?;
    all.hold("b", 3, &now, false)?;
    ensure!(std::fs::read_to_string(all.file("b", 3))? == now);
    ensure!(all.numbers("b") == [3], "{:?}", all.numbers("b"));
    ensure!(all.scenarios()? == ["a", "b"].map(str::to_owned).into());
    Ok(())
}

/// A folder for a number there is not, and differences that are not of the number before.
#[test]
fn what_nothing_reads_fails() -> anyhow::Result<()> {
    let (_dir, all) = three()?;
    std::fs::create_dir(all.dir.join("4"))?;
    refused(all.scenarios().map(|_| ()), "is no number's folder")?;
    for (sent, says) in [(json!([4]), "fewer lines"), (json!([1]), "last 2 lines")] {
        std::fs::create_dir_all(all.dir.join("2"))?;
        std::fs::write(all.file("a", 2), text(&json!({"got": [1], "sent": sent})))?;
        refused(all.at("a", 3).map(|_| ()), says)?;
    }
    Ok(())
}
