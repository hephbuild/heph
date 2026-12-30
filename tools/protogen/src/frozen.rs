//! What is merged never changes: compares a checkout with the tree it was branched off, which
//! `scripts/protocol-frozen.sh` hands over. The ledger's own test can't tell an edit to a merged
//! number from one to an open number, for whoever edits the schema edits the ledger too.
//!
//! Held, once the other tree has a ledger:
//! - every merged number: its line in the ledger, its elements, its golden, its vectors, its
//!   recordings, and the source of an old plugin with the defs it gives;
//! - the first handshake and the C layer, the format of digests, and the exceptions;
//! - the limits and heph's own hello, in the direction that breaks no plugin;
//! - the transcripts and the pinned plugins, which only grow.
//!
//! `protocol/marks.txt` is not: it may change with a review. A new `<N> break <what>` line in
//! `protocol/exceptions.txt` is the owner's decision, and lifts what number N defines and what the line
//! names of the limits and of heph's hello; nothing lifts the rest.

use crate::ledger::{Exception, Ledger};
use crate::place::{Places, SCHEMA};
use crate::vectors::{self, REVS};
use crate::{EXCEPTIONS, LEDGER, PACKAGE, Protocol, descriptor, digest, seal};
use anyhow::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const LIMITS: &str = "crates/plugin-abi/protocol/limits.txt";
const HEPH: &str = "crates/plugin-abi/protocol/heph.txt";
const AGREE: &str = "crates/plugin-abi/protocol/agree.vectors";
const INCLUDE: &str = "crates/plugin-abi/include";
const HEADER: &str = "crates/plugin-abi/include/heph_plugin.h";
const RULES: &str = "crates/plugin-abi/include/heph_plugin.rules.md";
const HELLO: &str = "proto/protocol/hello.proto";
const DIGEST_FORMS: &str = "tools/protogen/tests/toy/toy.lines";
const PINS: &str = "crates/bin-e2e/fixtures/plugins.lock";
const RECORDED: &str = "crates/plugin-test-fixture/tests/conformance/recorded";
/// Has `number_N.rs` and `number_N.json`, and the test that reads them, which is not held.
const OLD_SOURCES: &str = "crates/plugin-runtime/tests/old_sources";

const NEXT_NUMBER: &str = "leave it as it is, and give what you add a feature with `since` the next number; \
     what has to change is retired with `until` and replaced at the next number, with a converter";
const UNDO: &str = "a merged change is not undone by a revert, for plugins that were built with it stay; \
     stop using what it added, or let the next number reshape it back";
const LEAVE: &str = "restore it; plugins that are built rely on it";
const BY_OWNER: &str = "keep it, or have the owner decide the break and record it in protocol/exceptions.txt by this name";

/// Something merged that this checkout changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Break {
    /// Below the checkout.
    pub file: PathBuf,
    /// From 1. Of the merged file where `gone`.
    pub line: usize,
    /// What stood there is not in this checkout.
    pub gone: bool,
    pub rule: String,
    pub instead: &'static str,
}

/// What the comparison found.
#[derive(Debug, Default)]
pub struct Report {
    /// The newest merged number, 0 before the first merge.
    pub merged: u32,
    pub breaks: Vec<Break>,
    /// The lines that this checkout adds to `protocol/exceptions.txt`. Only the owner decides one.
    pub exceptions: Vec<String>,
}

/// A line that `here` has beside those of `master`.
struct Added<'a> {
    line: &'a str,
    /// What stands before it on master, and right behind it.
    before: &'a [&'a str],
    next: Option<&'a str>,
}

struct Gate<'a> {
    master: &'a Path,
    here: &'a Path,
    breaks: Vec<Break>,
    /// What the owner decided in this checkout, by number.
    decided: BTreeMap<u32, String>,
}

/// Compares the checkout at `here` with the tree at `master`, both on disk.
pub fn compare(master: &Path, here: &Path) -> anyhow::Result<Report> {
    let Some(text) = optional(&master.join(LEDGER))? else {
        return Ok(Report::default());
    };
    let ledger = Ledger::parse(&text).with_context(|| format!("reading {LEDGER} of master"))?;
    let merged = ledger.newest();
    if merged == 0 {
        return Ok(Report::default());
    }
    let mut gate = Gate {
        master,
        here,
        breaks: Vec::new(),
        decided: BTreeMap::new(),
    };
    gate.appended(Path::new(LEDGER), "the line of a merged number", UNDO)?;
    let ledger = match optional(&here.join(LEDGER))?.map(|text| Ledger::parse(&text)) {
        Some(Ok(ledger)) => ledger,
        Some(Err(err)) => {
            let rule = format!("the ledger does not read: {err:#}");
            gate.add(LEDGER, 1, rule, LEAVE);
            ledger
        }
        None => ledger,
    };
    let exceptions = gate.exceptions(&ledger)?;
    gate.numbers(merged, &ledger, &exceptions)?;
    gate.vectors(merged)?;
    gate.limits(ledger.newest() > merged)?;
    gate.heph()?;
    gate.fixed_texts()?;
    gate.first_pin()?;
    Ok(Report {
        merged,
        breaks: gate.breaks,
        exceptions: exceptions.lines,
    })
}

struct NewExceptions {
    lines: Vec<String>,
    /// The numbers whose golden may differ, for the tool that wrote it was wrong.
    recomputed: BTreeSet<u32>,
}

impl Gate<'_> {
    fn add(&mut self, file: impl AsRef<Path>, line: usize, rule: String, instead: &'static str) {
        self.breaks.push(Break {
            file: file.as_ref().to_owned(),
            line,
            gone: false,
            rule,
            instead,
        });
    }

    fn gone(&mut self, file: impl AsRef<Path>, line: usize, rule: String, instead: &'static str) {
        self.add(file, line, rule, instead);
        if let Some(last) = self.breaks.last_mut() {
            last.gone = true;
        }
    }

    /// The file on master and here. `None` when master has none, and, as a break, when this
    /// checkout has none any more.
    fn both(&mut self, file: &Path) -> anyhow::Result<Option<(String, String)>> {
        let Some(master) = optional(&self.master.join(file))? else {
            return Ok(None);
        };
        let here = optional(&self.here.join(file))?;
        if here.is_none() {
            let rule = "the file is merged, and is gone".to_owned();
            self.gone(file, 1, rule, UNDO);
        }
        Ok(here.map(|here| (master, here)))
    }

    /// Nothing changes but that lines come at the end.
    fn appended(
        &mut self,
        file: &Path,
        what: &str,
        instead: &'static str,
    ) -> anyhow::Result<Vec<String>> {
        let Some((master, here)) = self.both(file)? else {
            return Ok(Vec::new());
        };
        let (master, here) = (lines(&master), lines(&here));
        let differs = master
            .iter()
            .enumerate()
            .find(|(i, line)| here.get(*i) != Some(*line));
        if let Some((i, line)) = differs {
            let rule = format!(
                "{what} never changes, and new lines come at the end: `{}` is merged",
                line.trim_end()
            );
            self.add(file, i.saturating_add(1), rule, instead);
            return Ok(Vec::new());
        }
        let new = here.iter().skip(master.len());
        Ok(new.map(|line| line.trim_end().to_owned()).collect())
    }

    /// Nothing changes at all.
    fn whole(&mut self, file: &Path, what: &str, instead: &'static str) -> anyhow::Result<()> {
        let Some((master, here)) = self.both(file)? else {
            return Ok(());
        };
        if let Some(line) = first_difference(&master, &here) {
            self.add(file, line, format!("{what} never changes"), instead);
        }
        Ok(())
    }

    /// Every line stays, in its order, and `may_add` says which ones may come between.
    fn kept(
        &mut self,
        file: &str,
        what: &str,
        instead: &'static str,
        may_add: impl Fn(&Added<'_>) -> bool,
    ) -> anyhow::Result<()> {
        let Some((master, here)) = self.both(Path::new(file))? else {
            return Ok(());
        };
        let (master, here) = (lines(&master), lines(&here));
        let mut at = 0;
        for i in 0..=master.len() {
            let (before, rest) = master.split_at(i);
            let next = rest.first().copied();
            let found = here
                .iter()
                .skip(at)
                .position(|line| Some(*line) == next)
                .or_else(|| next.is_none().then(|| here.len().saturating_sub(at)));
            let Some(found) = found else {
                let rule = format!(
                    "{what} never changes: `{}` is gone",
                    next.unwrap_or_default().trim()
                );
                self.gone(file, i.saturating_add(1), rule, instead);
                continue;
            };
            for (j, line) in here.iter().enumerate().skip(at).take(found) {
                if !may_add(&Added { line, before, next }) {
                    let rule = format!("{what} never changes: `{}` cannot come here", line.trim());
                    self.add(file, j.saturating_add(1), rule, instead);
                }
            }
            at = at.saturating_add(found).saturating_add(1);
        }
        Ok(())
    }

    fn exceptions(&mut self, ledger: &Ledger) -> anyhow::Result<NewExceptions> {
        let lines = self.appended(Path::new(EXCEPTIONS), "an exception", LEAVE)?;
        let mut recomputed = BTreeSet::new();
        if !lines.is_empty() {
            let text = lines.join("\n") + "\n";
            match Exception::parse_all(&text, ledger) {
                Ok(new) => {
                    for exception in new {
                        match exception {
                            Exception::Break { number, what } => {
                                self.decided.insert(number, what);
                            }
                            Exception::Recomputed { number, .. } => {
                                recomputed.insert(number);
                            }
                        }
                    }
                }
                Err(err) => {
                    let rule = format!("what is new does not read: {err:#}");
                    self.add(EXCEPTIONS, 1, rule, LEAVE);
                }
            }
        }
        Ok(NewExceptions { lines, recomputed })
    }

    /// Whether the owner decided a break of what has this name, in this checkout.
    fn decided(&self, name: &str) -> bool {
        let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.');
        self.decided.values().any(|what| {
            what.split(|c| !part(c))
                .any(|word| word.trim_end_matches('.') == name)
        })
    }

    /// The elements of each number, both trees read by this tool, and the goldens.
    fn numbers(
        &mut self,
        merged: u32,
        ledger: &Ledger,
        exceptions: &NewExceptions,
    ) -> anyhow::Result<()> {
        let (master, were) =
            schema(self.master).context("reading the schema of master with this tool")?;
        let (here, are) = match schema(self.here) {
            Ok(schema) => schema,
            Err(err) => {
                let rule =
                    format!("the schema does not read, so nothing says what it keeps: {err:#}");
                self.add(SCHEMA, 1, rule, NEXT_NUMBER);
                return Ok(());
            }
        };
        // `Gate::vectors` compares those of merged numbers, line by line.
        let none = BTreeMap::new();
        for number in 1..=merged {
            let golden = seal::golden(number);
            if self.decided.contains_key(&number) {
                continue;
            }
            if !exceptions.recomputed.contains(&number) {
                self.whole(&golden, "what the digest of a merged number covers", LEAVE)?;
            }
            let was = digest::lines(&master, &none, number);
            let is = digest::lines(&here, &none, number);
            self.elements(number, (&was, &were), (&is, &are));
        }
        // A new number's vectors have to be there and to fit: `protogen check` says that.
        let vectors = vectors::read(&self.here.join(REVS), &here)?;
        for entry in ledger.0.iter().filter(|entry| entry.number > merged) {
            let golden = seal::golden(entry.number);
            let is = digest::lines(&here, &vectors.hashes, entry.number).concat();
            if optional(&self.here.join(&golden))?.as_deref() != Some(&is) {
                let rule = format!(
                    "number {} is new, and this file does not have its lines",
                    entry.number
                );
                self.add(golden, 1, rule, "run `cargo run -p protogen -- seal`");
            }
        }
        Ok(())
    }

    fn elements(
        &mut self,
        number: u32,
        (was, were): (&[String], &Places),
        (is, are): (&[String], &Places),
    ) {
        let place = |places: &Places, line: &str| {
            let found = places.of(line);
            found.unwrap_or_else(|| (PathBuf::from(SCHEMA), 1))
        };
        let (was, mut is) = (by_key(was), by_key(is));
        for (key, old) in was {
            match is.remove(key) {
                Some(new) if new == old => {}
                Some(new) => {
                    let (file, line) = place(are, new);
                    let rule = format!(
                        "number {number} is merged, and what it defines never changes: was `{old}`, is `{new}`"
                    );
                    self.add(file, line, rule, NEXT_NUMBER);
                }
                None => {
                    let (file, line) = place(were, old);
                    let rule = format!(
                        "number {number} is merged, and what it defines never goes: `{old}` is gone"
                    );
                    self.gone(file, line, rule, NEXT_NUMBER);
                }
            }
        }
        for new in is.into_values() {
            let (file, line) = place(are, new);
            let rule = format!("number {number} is merged, and nothing joins it: `{new}` is new");
            self.add(file, line, rule, NEXT_NUMBER);
        }
    }

    /// The recorded inputs and outputs of each merged number's converter.
    fn vectors(&mut self, merged: u32) -> anyhow::Result<()> {
        let what = "what a merged converter does";
        let revs = Path::new(REVS);
        let on_master = files(&self.master.join(revs), revs)?;
        for file in on_master.iter().filter(|file| is_vectors(file)) {
            if !number_of(file, "r").is_some_and(|number| self.decided.contains_key(&number)) {
                self.whole(file, what, NEXT_NUMBER)?;
            }
        }
        for file in files(&self.here.join(revs), revs)? {
            let old = number_of(&file, "r").is_some_and(|number| number <= merged);
            if is_vectors(&file) && old && !on_master.contains(&file) {
                let rule = "a merged number gets no converter later".to_owned();
                self.add(file, 1, rule, NEXT_NUMBER);
            }
        }
        Ok(())
    }

    fn limits(&mut self, new_number: bool) -> anyhow::Result<()> {
        const RAISE: &str = "give the raise or the new limit a feature of the side that receives, \
             and so the next number; a lower one is a break, which only the owner decides \
             (protocol/exceptions.txt, by this name)";
        let Some((master, here)) = self.both(Path::new(LIMITS))? else {
            return Ok(());
        };
        let mut rows = BTreeMap::new();
        for (i, line) in here.lines().enumerate() {
            match row(line) {
                Some((name, value, kind)) => {
                    rows.insert(name, (i.saturating_add(1), value, kind));
                }
                None => {
                    let rule = format!("`{line}` is no limit");
                    self.add(LIMITS, i.saturating_add(1), rule, LEAVE);
                }
            }
        }
        for (i, line) in master.lines().enumerate() {
            let (name, was, kind) = row(line)
                .with_context(|| format!("reading the limit `{line}` of {LIMITS} on master"))?;
            let now = rows.remove(name);
            if self.decided(name) {
                continue;
            }
            let Some((at, is, now)) = now else {
                let rule = format!("the limit `{name}` is merged, and is gone");
                self.gone(LIMITS, i.saturating_add(1), rule, RAISE);
                continue;
            };
            let rule = if now != kind {
                format!(
                    "what the limit `{name}` counts, whose it is, what happens over it and which way it may move never change"
                )
            } else if is == was || later(kind) == "Either" {
                continue;
            } else if later(kind) == "Never" {
                format!("the limit `{name}` never moves")
            } else if is < was {
                format!("the limit `{name}` is never lowered: was {was}, is {is}")
            } else if later(kind) == "Up" && !new_number {
                format!("the limit `{name}` is raised under a new number only: was {was}, is {is}")
            } else {
                continue;
            };
            self.add(LIMITS, at, rule, RAISE);
        }
        for (name, (at, _, kind)) in rows {
            let free = matches!(later(kind), "Either" | "UpFreely");
            if !free && !new_number && !self.decided(name) {
                let rule = format!("`{name}` is a new limit, and refuses what was fine");
                self.add(LIMITS, at, rule, RAISE);
            }
        }
        Ok(())
    }

    /// What heph asks of a plugin never grows, and what it provides never shrinks.
    fn heph(&mut self) -> anyhow::Result<()> {
        let Some((master, here)) = self.both(Path::new(HEPH))? else {
            return Ok(());
        };
        let name = |line: &str| {
            let mut words = line.split(' ');
            let first = words.next().unwrap_or_default().to_owned();
            match words.next() {
                Some(second) if first != "min" => second.to_owned(),
                _ => first,
            }
        };
        for (i, line) in master.lines().enumerate() {
            if !here.lines().any(|now| now == line) && !self.decided(&name(line)) {
                let rule = format!("heph never takes back what its hello says: `{line}` is gone");
                self.gone(HEPH, i.saturating_add(1), rule, BY_OWNER);
            }
        }
        for (i, line) in here.lines().enumerate() {
            let old = line.starts_with("provides ") || master.lines().any(|was| was == line);
            if !old && !self.decided(&name(line)) {
                let rule = format!("heph never asks more of a plugin: `{line}` is new");
                self.add(HEPH, i.saturating_add(1), rule, BY_OWNER);
            }
        }
        Ok(())
    }

    fn fixed_texts(&mut self) -> anyhow::Result<()> {
        self.kept(
            AGREE,
            "how two hellos agree",
            "restore it; only `feature` lines may be added",
            |added| added.line.starts_with("feature "),
        )?;
        self.kept(
            HELLO,
            "the first handshake",
            "restore it; only fields and comments may be added",
            |added| hello_may_have(added.line),
        )?;
        self.kept(
            HEADER,
            "the C layer",
            "restore it; a function comes at the end of a table, anything else outside every struct",
            header_may_have,
        )?;
        self.kept(
            RULES,
            "a rule of the C layer",
            "restore it; an added function brings rules of its own, on lines of their own",
            |_| true,
        )?;
        self.kept(
            DIGEST_FORMS,
            "the format of digests",
            "restore it, and show a new form with a new element of the toy protocol",
            |_| true,
        )?;
        let grows = "restore it; what is new goes at the end, or in a file of its own";
        self.appended(Path::new(PINS), "a pinned plugin", grows)?;
        let transcripts = files(&self.master.join("crates"), Path::new("crates"))?;
        for file in transcripts
            .iter()
            .filter(|f| f.iter().any(|part| part == "transcripts"))
        {
            self.appended(file, "what an old peer is sent", grows)?;
        }
        for file in files(&self.master.join(RECORDED), Path::new(RECORDED))? {
            // Number 1's are beside the folders of the later ones.
            let folder = file.parent().and_then(Path::file_name);
            let folder = folder.and_then(|name| name.to_str()?.parse().ok());
            if !self.decided.contains_key(&folder.unwrap_or(1)) {
                let what = "what a plugin and heph say at a merged number";
                let anew = "restore it; what is new is recorded in a scenario of its own";
                self.whole(&file, what, anew)?;
            }
        }
        for file in files(&self.master.join(OLD_SOURCES), Path::new(OLD_SOURCES))? {
            if number_of(&file, "number_").is_some_and(|n| !self.decided.contains_key(&n)) {
                let what = "an old plugin's source, or a def it gives,";
                let heph = "restore it; it is the change in heph or in the SDK that is wrong";
                self.whole(&file, what, heph)?;
            }
        }
        Ok(())
    }

    /// Until the first published plugin is pinned nothing real stands for number 1, so the
    /// protocol waits for the PR that pins it.
    fn first_pin(&mut self) -> anyhow::Result<()> {
        let pinned = |text: &str| {
            let mut lines = text.lines().map(str::trim);
            lines.any(|line| !line.is_empty() && !line.starts_with('#'))
        };
        let Some(master) = optional(&self.master.join(PINS))? else {
            return Ok(());
        };
        let here = optional(&self.here.join(PINS))?.unwrap_or_default();
        if pinned(&master) || pinned(&here) {
            return Ok(());
        }
        let mut protocol: BTreeSet<PathBuf> =
            [LEDGER, LIMITS, HEPH, AGREE].map(PathBuf::from).into();
        for dir in [SCHEMA, INCLUDE, REVS].map(Path::new) {
            for root in [self.master, self.here] {
                protocol.extend(files(&root.join(dir), dir)?);
            }
        }
        for file in protocol {
            if optional(&self.master.join(&file))? != optional(&self.here.join(&file))? {
                let rule =
                    format!("the protocol waits until {PINS} pins the first published plugin");
                let instead = "land the PR that pins it first";
                self.add(file, 1, rule, instead);
                break;
            }
        }
        Ok(())
    }
}

/// The elements alone. Whether they keep the other rules is `protogen check`'s to say: one that is
/// broken must not hide what became of a merged number.
fn schema(root: &Path) -> anyhow::Result<(Protocol, Places)> {
    let set = descriptor::build(root, Path::new(SCHEMA))?;
    let protocol = Protocol::read(&set, PACKAGE)?;
    Ok((protocol, Places::read(root, &set)?))
}

/// `None` when there is no such file.
fn optional(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Every file below `dir`, named below `name`. None when there is no such directory.
fn files(dir: &Path, name: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    let mut open = vec![(dir.to_owned(), name.to_owned())];
    while let Some((dir, name)) = open.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("listing {}", dir.display())),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
            let kind = entry
                .file_type()
                .with_context(|| format!("looking at {}", entry.path().display()))?;
            let name = name.join(entry.file_name());
            if kind.is_dir() {
                open.push((entry.path(), name));
            } else {
                out.insert(name);
            }
        }
    }
    Ok(out)
}

/// With their line ends, so that a changed one shows.
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn first_difference(a: &str, b: &str) -> Option<usize> {
    let (a, b) = (lines(a), lines(b));
    let differs = (0..a.len().max(b.len())).find(|i| a.get(*i) != b.get(*i))?;
    Some(differs.saturating_add(1))
}

/// The digest's lines by the element each is about.
fn by_key(lines: &[String]) -> BTreeMap<&str, &str> {
    let key = |line: &str| {
        let words = if line.starts_with("retire ") { 3 } else { 2 };
        line.match_indices(' ')
            .nth(words - 1)
            .map_or(line.len(), |(at, _)| at)
    };
    lines
        .iter()
        .map(|line| line.trim_end())
        .map(|line| (line.get(..key(line)).unwrap_or(line), line))
        .collect()
}

/// `NAME value unit=… receiver=… over=… later=…`: the name, the value and the rest.
fn row(line: &str) -> Option<(&str, u64, &str)> {
    let (name, rest) = line.split_once(' ')?;
    let (value, kind) = rest.split_once(' ')?;
    Some((name, value.parse().ok()?, kind))
}

fn later(kind: &str) -> &str {
    kind.rsplit_once("later=").map_or("", |(_, later)| later)
}

fn is_vectors(file: &Path) -> bool {
    file.extension().is_some_and(|ext| ext == "vectors")
}

/// The number behind `before` in a file's name, such as `r` in `rNNNN.vectors`.
fn number_of(file: &Path, before: &str) -> Option<u32> {
    let stem = file.file_stem()?.to_str()?;
    stem.strip_prefix(before)?.parse().ok()
}

/// A comment, an empty line, or a field without annotations.
fn hello_may_have(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with("//") {
        return true;
    }
    let line = line.strip_prefix("repeated ").unwrap_or(line);
    let words: Vec<&str> = line.split(' ').collect();
    let [ty, name, "=", number] = words.as_slice() else {
        return false;
    };
    let word = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    let number = number.strip_suffix(';').unwrap_or_default();
    word(ty) && word(name) && number.parse::<u32>().is_ok()
}

/// In a table only at its end, in any other struct never.
fn header_may_have(added: &Added<'_>) -> bool {
    let mut table = None;
    for line in added.before {
        let opens = line.contains('{') && !line.contains('}');
        if opens && line.starts_with("struct ") {
            table = Some(true);
        } else if opens && line.starts_with("typedef struct ") {
            table = Some(false);
        } else if line.starts_with('}') {
            table = None;
        }
    }
    match table {
        None => true,
        Some(grows) => grows && added.next.is_some_and(|next| next.starts_with('}')),
    }
}

impl std::fmt::Display for Break {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gone = if self.gone { " (on master)" } else { "" };
        write!(
            f,
            "{}:{}{gone}: {}\n    instead: {}",
            self.file.display(),
            self.line,
            self.rule,
            self.instead
        )
    }
}
